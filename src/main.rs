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
mod conv_tables;

use block_device::{OpenMode, WindowsBlockDevice};
use std::borrow::Cow;
use std::io::{Read, Write, SeekFrom};
use std::time::Instant;

// ===== Output target enum =====
//
// We need an enum instead of Box<dyn Write> because conv=sparse requires
// seeking past all-NUL blocks, which is only possible on devices/files
// that implement Seek.  With Box<dyn Write> we cannot downcast to Seek,
// so sparse would silently write zeros instead of seeking.
//
// OutputTarget::Device wraps WindowsBlockDevice (implements Write + Seek).
// OutputTarget::Stdout wraps std::io::Stdout (Write only, no Seek).

#[cfg(windows)]
enum OutputTarget {
    Device(WindowsBlockDevice),
    Stdout(std::io::Stdout),
}

#[cfg(windows)]
impl Write for OutputTarget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            OutputTarget::Device(d) => d.write(buf),
            OutputTarget::Stdout(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            OutputTarget::Device(d) => Write::flush(d),
            OutputTarget::Stdout(s) => s.flush(),
        }
    }
}

#[cfg(windows)]
impl OutputTarget {
    /// Try to seek forward by `n` bytes (for conv=sparse).
    /// Returns true if seek succeeded (device), false if not possible (stdout).
    fn try_sparse_seek(&mut self, n: u64) -> bool {
        match self {
            OutputTarget::Device(d) => d.seek_relative(n as i64).is_ok(),
            OutputTarget::Stdout(_) => false,
        }
    }

    /// Set the final file size (for conv=sparse on regular files).
    /// On a raw device this is a no-op. On a regular file, this calls
    /// SetEndOfFile to create the correct file size including holes.
    fn finalize_sparse_size(&mut self, size: u64) -> Result<(), String> {
        match self {
            OutputTarget::Device(d) if !d.is_raw_device() => d.set_file_size(size),
            _ => Ok(()),
        }
    }
}

// ===== Program name detection =====
//
// When invoked as "dd.exe" (alias created by windd_setup), behave exactly like
// GNU dd: use "dd" as program name in all messages. Otherwise use "windd".

#[allow(dead_code)]
fn prog_name_static() -> &'static str {
    use std::sync::OnceLock;
    static NAME: OnceLock<&'static str> = OnceLock::new();
    NAME.get_or_init(|| {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if exe == "dd.exe" || exe == "dd" { "dd" } else { "windd" }
    })
}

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

// ===== Signal handling (Windows) =====
//
// GNU dd catches SIGINT (Ctrl+C) and SIGINFO/SIGUSR1 to print stats.
// On Windows, we use SetConsoleCtrlHandler to catch CTRL_C_EVENT and
// CTRL_BREAK_EVENT. On Ctrl+C, we print stats then exit; on Ctrl+Break,
// we print stats and continue (matching GNU dd's SIGUSR1 behavior).

use std::sync::atomic::{AtomicI32, Ordering};

static INTERRUPT_SIGNAL: AtomicI32 = AtomicI32::new(0);
static INFO_SIGNAL_COUNT: AtomicI32 = AtomicI32::new(0);

extern "system" fn console_ctrl_handler(ctrl_type: u32) -> windows::Win32::Foundation::BOOL {
    match ctrl_type {
        0 => { // CTRL_C_EVENT
            INTERRUPT_SIGNAL.store(1, Ordering::Relaxed);
            // Prevent the default "terminate process" behavior
            windows::Win32::Foundation::TRUE
        }
        1 => { // CTRL_BREAK_EVENT — treat as SIGUSR1 (print stats, continue)
            INFO_SIGNAL_COUNT.fetch_add(1, Ordering::Relaxed);
            windows::Win32::Foundation::TRUE
        }
        _ => windows::Win32::Foundation::FALSE,
    }
}

#[cfg(windows)]
fn install_signal_handlers() {
    unsafe {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
}

#[cfg(not(windows))]
fn install_signal_handlers() {}

fn process_signals(s: &Settings, stats: &mut Stats, prog: &str) -> bool {
    // Returns true if we should exit (interrupt received)
    let interrupt = INTERRUPT_SIGNAL.load(Ordering::Relaxed);
    let infos = INFO_SIGNAL_COUNT.swap(0, Ordering::Relaxed);

    if infos > 0 || interrupt > 0 {
        print_stats(s, stats, prog, true);
    }

    interrupt > 0
}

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

    // Handle xM format (e.g., "2xM" = 2*1M) — GNU dd extension
    if let Some(stripped) = s.strip_suffix("xM") {
        let n: u64 = stripped.parse().map_err(|_| format!("invalid number: '{}'", s))?;
        return Ok(n * 1024 * 1024);
    }

    // Check for unsupported large suffixes
    if s.ends_with("ZiB") || s.ends_with("YiB") || s.ends_with("RiB") || s.ends_with("QiB")
       || s.ends_with("ZB") || s.ends_with("YB") || s.ends_with("RB") || s.ends_with("QB")
       || s.ends_with('Z') || s.ends_with('Y') || s.ends_with('R') || s.ends_with('Q') {
        return Err(format!("size suffix too large for u64: '{}'", s));
    }

    let suffixes: &[(&str, u64)] = &[
        ("KiB", 1024),
        ("MiB", 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("TiB", 1024u64 * 1024 * 1024 * 1024),
        ("PiB", 1024u64 * 1024 * 1024 * 1024 * 1024),
        ("EiB", 1024u64 * 1024 * 1024 * 1024 * 1024 * 1024),
        ("kB", 1000),
        ("MB", 1000_000),
        ("GB", 1000_000_000),
        ("TB", 1000_000_000_000),
        ("PB", 1000_000_000_000_000),
        ("EB", 1000_000_000_000_000_000),
        ("K", 1024),
        ("M", 1024 * 1024),
        ("G", 1024 * 1024 * 1024),
        ("T", 1024u64 * 1024 * 1024 * 1024),
        ("P", 1024u64 * 1024 * 1024 * 1024 * 1024),
        ("E", 1024u64 * 1024 * 1024 * 1024 * 1024 * 1024),
        ("c", 1),
        ("w", 2),
        ("b", 512),
    ];

    // Try each suffix from longest to shortest
    for &(suffix, mult) in suffixes {
        if let Some(num_str) = s.strip_suffix(suffix) {
            // Use integer arithmetic to avoid f64 precision loss for large values.
            // GNU dd allows fractional sizes like "1.5K" — for those we fall back to f64.
            if let Ok(n) = num_str.parse::<u64>() {
                return n.checked_mul(mult)
                    .ok_or_else(|| format!("size overflow: '{}'", s));
            }
            // Fractional input (e.g. "1.5K") — use f64 with precision warning
            let n: f64 = num_str.parse().map_err(|_| format!("invalid number: '{}'", s))?;
            return Ok((n * mult as f64) as u64);
        }
    }

    // No suffix — plain number
    s.parse::<u64>().map_err(|_| format!("invalid number: '{}'", s))
}

/// Parse a size string and reject zero (used by bs=, ibs=, obs=).
/// GNU dd prints: "invalid number: 'X': Value too small for this data type"
fn parse_size_nonzero(val: &str, prog: &str) -> Result<u64, String> {
    let size = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
    if size == 0 {
        return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
    }
    Ok(size)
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
    Noxfer,   // suppress final transfer stats (bytes/speed), keep records
    Default,  // print records + bytes/speed (GNU dd default)
    Progress, // show periodic transfer stats + final records + bytes/speed
}

impl Default for StatusLevel {
    fn default() -> Self { StatusLevel::Default }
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

fn parse_conv(s: &str, prog: &str) -> Result<Vec<Conv>, String> {
    let mut result = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        // GNU dd: ascii implies unblock, ebcdic/ibm imply block
        let convs = match part {
            "ascii" => vec![Conv::Ascii, Conv::Unblock],
            "ebcdic" => vec![Conv::Ebcdic, Conv::Block],
            "ibm" => vec![Conv::Ibm, Conv::Block],
            "block" => vec![Conv::Block],
            "unblock" => vec![Conv::Unblock],
            "lcase" => vec![Conv::Lcase],
            "ucase" => vec![Conv::Ucase],
            "swab" => vec![Conv::Swab],
            "noerror" => vec![Conv::NoError],
            "sync" => vec![Conv::Sync],
            "sparse" => vec![Conv::Sparse],
            "excl" => vec![Conv::Excl],
            "nocreat" => vec![Conv::Nocreat],
            "notrunc" => vec![Conv::Notrunc],
            "fdatasync" => vec![Conv::Fdatasync],
            "fsync" => vec![Conv::Fsync],
            "" => continue,
            _ => return Err(format!("{}: invalid conversion: '{}'", prog, part)),
        };
        for c in convs {
            if !result.contains(&c) {
                result.push(c);
            }
        }
    }
    // Validate mutually exclusive conversions (like GNU dd)
    let has_ascii = result.contains(&Conv::Ascii);
    let has_ebcdic = result.contains(&Conv::Ebcdic);
    let has_ibm = result.contains(&Conv::Ibm);
    if (has_ascii as u8 + has_ebcdic as u8 + has_ibm as u8) > 1 {
        return Err(format!("{}: cannot combine any two of {{ascii,ebcdic,ibm}}", prog));
    }
    if result.contains(&Conv::Block) && result.contains(&Conv::Unblock) {
        return Err(format!("{}: cannot combine block and unblock", prog));
    }
    if result.contains(&Conv::Lcase) && result.contains(&Conv::Ucase) {
        return Err(format!("{}: cannot combine lcase and ucase", prog));
    }
    if result.contains(&Conv::Excl) && result.contains(&Conv::Nocreat) {
        return Err(format!("{}: cannot combine excl and nocreat", prog));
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
    CountBytes,
    SkipBytes,
    SeekBytes,
}

fn parse_flags(s: &str, prog: &str, is_input: bool) -> Result<Vec<IoFlag>, String> {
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
            "count_bytes" => IoFlag::CountBytes,
            "skip_bytes" => IoFlag::SkipBytes,
            "seek_bytes" => IoFlag::SeekBytes,
            "" => continue,
            _ => return Err(format!("{}: invalid {} flag: '{}'", prog, if is_input { "input" } else { "output" }, part)),
        };
        // GNU dd: fullblock, count_bytes, skip_bytes are iflag-only;
        //          seek_bytes is oflag-only
        if !is_input && (flag == IoFlag::Fullblock || flag == IoFlag::CountBytes || flag == IoFlag::SkipBytes) {
            return Err(format!("{}: invalid output flag: '{}'", prog, part));
        }
        if is_input && flag == IoFlag::SeekBytes {
            return Err(format!("{}: invalid input flag: '{}'", prog, part));
        }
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
    cbs: u64,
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
    // Track whether bs= was explicitly set.
    // When bs= is set, ibs==obs==bs, and GNU dd uses a single buffer (no TWOBUFS).
    // When bs= is NOT set, ibs and obs may differ, requiring TWOBUFS (separate
    // input/output buffers with accumulation).  Some conv= options also force
    // TWOBUFS regardless of bs=.
    bs_explicit: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            if_path: None,
            of_path: None,
            bs: 512,
            ibs: 512,
            obs: 512,
            cbs: 0,
            count: None,
            skip: None,
            seek: None,
            status: StatusLevel::Default,
            conv: Vec::new(),
            iflag: Vec::new(),
            oflag: Vec::new(),
            list: false,
            verify: false,
            decompress: false,
            bs_explicit: false,
        }
    }
}

// ===== Statistics tracking =====

struct Stats {
    records_in_full: u64,
    records_in_partial: u64,
    records_out_full: u64,
    records_out_partial: u64,
    bytes_copied: u64,
    blocks_copied: u64,
    start: Instant,
    last_progress: Instant,
    progress_printed: bool,
    last_progress_line_len: usize,
}

impl Stats {
    fn new() -> Self {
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

// ===== Argument parsing =====

fn print_help(prog: &str) {
    // GNU dd prints --help to stdout, matching usage() in src/dd.c
    // Using a raw string to preserve all leading whitespace exactly.
    let text = r##"Usage: {prog} [OPERAND]...
  or:  {prog} OPTION
Copy a file, converting and formatting according to the operands.

  bs=BYTES        read and write up to BYTES bytes at a time (default: 512);
                  overrides ibs and obs
  cbs=BYTES       convert BYTES bytes at a time
  conv=CONVS      convert the file as per the comma separated symbol list
  count=N         copy only N input blocks
  ibs=BYTES       read up to BYTES bytes at a time (default: 512)
  if=FILE         read from FILE instead of stdin
  iflag=FLAGS     read as per the comma separated symbol list
  obs=BYTES       write BYTES bytes at a time (default: 512)
  of=FILE         write to FILE instead of stdout
  oflag=FLAGS     write as per the comma separated symbol list
  seek=N          (or oseek=N) skip N obs-sized output blocks
  skip=N          (or iseek=N) skip N ibs-sized input blocks
  status=LEVEL    The LEVEL of information to print to stderr;
                  'none' suppresses everything but error messages,
                  'noxfer' suppresses the final transfer statistics,
                  'progress' shows periodic transfer statistics

N and BYTES may be followed by the following multiplicative suffixes:
c=1, w=2, b=512, kB=1000, K=1024, MB=1000*1000, M=1024*1024, xM=M,
GB=1000*1000*1000, G=1024*1024*1024, and so on for T, P, E, Z, Y, R, Q.
Binary prefixes can be used, too: KiB=K, MiB=M, and so on.
If N ends in 'B', it counts bytes not blocks.

Each CONV symbol may be:

  ascii     from EBCDIC to ASCII
  ebcdic    from ASCII to EBCDIC
  ibm       from ASCII to alternate EBCDIC
  block     pad newline-terminated records with spaces to cbs-size
  unblock   replace trailing spaces in cbs-size records with newline
  lcase     change upper case to lower case
  ucase     change lower case to upper case
  sparse    try to seek rather than write all-NUL output blocks
  swab      swap every pair of input bytes
  sync      pad every input block with NULs to ibs-size; when used
            with block or unblock, pad with spaces rather than NULs
  excl      fail if the output file already exists
  nocreat   do not create the output file
  notrunc   do not truncate the output file
  noerror   continue after read errors
  fdatasync  physically write output file data before finishing
  fsync     likewise, but also write metadata

Each FLAG symbol may be:

  append    append mode (makes sense only for output; conv=notrunc suggested)
  direct    use direct I/O for data
  directory  fail unless a directory
  dsync     use synchronized I/O for data
  sync      likewise, but also for metadata
  fullblock  accumulate full blocks of input (iflag only)
  nonblock  use non-blocking I/O
  noatime   do not update access time
  nocache   Request to drop cache.  See also oflag=sync
  noctty    do not assign controlling terminal from file
  nofollow  do not follow symlinks

Sending a USR1 signal to a running 'dd' process makes it
print I/O statistics to standard error and then resume copying.

Options are:

  --help        display this help and exit
  --version     output version information and exit

Non-standard extensions (windd):
  --list          List available block devices
  --verify        Verify output after write (read-back comparison)
  --decompress    Decompress .gz/.zip/.xz/.bz2 input before writing
"##;
    let help = text.replace("{prog}", prog);
    print!("{help}");
}

fn parse_args(args: Vec<String>, prog: &str) -> Result<Settings, String> {
    let mut settings = Settings::default();

    for arg in &args {
        if arg == "--help" || arg == "-h" || arg == "/?" {
            print_help(prog);
            std::process::exit(0);
        }
        if arg == "--version" || arg == "-V" {
            // windd is an independent project, not GNU coreutils.
            // --version goes to stdout (matching GNU dd convention).
            // prog is "dd" when invoked as dd.exe, "windd" otherwise.
            println!("{} (windd) {}", prog, env!("CARGO_PKG_VERSION"));
            println!("Copyright (C) 2024 windd@31i45");
            println!("License MIT <https://opensource.org/licenses/MIT>.");
            println!("This is free software: you are free to change and redistribute it.");
            println!("There is NO WARRANTY, to the extent permitted by law.");
            println!();
            println!("Written by 31i45.");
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
                    settings.bs = parse_size_nonzero(val, prog)?;
                    settings.ibs = settings.bs;
                    settings.obs = settings.bs;
                    settings.bs_explicit = true;
                }
                "ibs" => {
                    // GNU dd: bs= takes precedence — when bs= is set, ibs= is
                    // accepted but the value is stored in bs (already done above).
                    // Here we store ibs for TWOBUFS logic, but bs= already set
                    // ibs=bs, so this only updates if bs= was NOT set first.
                    if !settings.bs_explicit {
                        settings.ibs = parse_size_nonzero(val, prog)?;
                    }
                }
                "obs" => {
                    // Same as ibs: bs= takes precedence.
                    if !settings.bs_explicit {
                        settings.obs = parse_size_nonzero(val, prog)?;
                    }
                }
                "cbs" => {
                    settings.cbs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                }
                "count" => settings.count = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                "skip" => settings.skip = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                "seek" => settings.seek = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                "status" => {
                    settings.status = match val {
                        "none" => StatusLevel::None,
                        "noxfer" => StatusLevel::Noxfer,
                        "progress" => StatusLevel::Progress,
                        "" => StatusLevel::Default, // GNU dd: status="" means default
                        _ => return Err(format!("{}: unrecognized status level: '{}'", prog, val)),
                    };
                }
                "conv" => settings.conv = parse_conv(val, prog)?,
                "iflag" => settings.iflag = parse_flags(val, prog, true)?,
                "oflag" => settings.oflag = parse_flags(val, prog, false)?,
                // Aliases (GNU dd accepts these)
                "iseek" => settings.skip = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                "oseek" => settings.seek = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                _ => return Err(format!("{}: unrecognized operand: '{}'", prog, arg)),
            }
        } else {
            return Err(format!("{}: unrecognized operand: '{}'", prog, arg));
        }
    }

    // Validate cbs is set when block/unblock is used
    // (GNU dd: if cbs=0, block/unblock are silently disabled, but we
    //  give a clear error since it's almost certainly a user mistake)
    if (settings.conv.contains(&Conv::Block) || settings.conv.contains(&Conv::Unblock))
        && settings.cbs == 0
    {
        // GNU dd silently disables block/unblock when cbs=0
        // We match that behavior by removing them
        settings.conv.retain(|c| *c != Conv::Block && *c != Conv::Unblock);
    }

    Ok(settings)
}

// ===== Main entry point =====

fn main() {
    setup_console_utf8();
    install_signal_handlers();

    let prog = prog_name_static();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let settings = match parse_args(args, prog) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}", e);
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
                eprintln!("{}: error listing drives: {}", prog, e);
                std::process::exit(1);
            }
        }
    }

    // Check elevation if writing to a device
    if let Some(ref of_path) = settings.of_path {
        if volume::is_device_path(of_path) && !flasher::is_elevated() {
            eprintln!("{}: failed to open '{}': Permission denied", prog, of_path);
            eprintln!("  Administrator privileges required to write to raw disk.");
            eprintln!("  Re-run from an elevated terminal (cmd as Administrator / PowerShell as Administrator).");
            std::process::exit(1);
        }
    }

    let mut stats = Stats::new();
    if let Err(e) = run_dd(&settings, &mut stats, prog) {
        // GNU dd: if progress was printed, add a newline first
        if stats.progress_printed {
            eprintln!();
        }
        eprintln!("{}", e);
        std::process::exit(1);
    }
}

// ===== dd core copy logic — refactored into orchestration + sub-functions =====
//
// The original run_dd() was 540 lines, mixing input opening, skip, output
// opening, the copy loop, EOF flush, and finish.  It violated every book's
// function-size guideline ("functions should do one thing" — Clean Code;
// "deep modules, shallow interfaces" — Philosophy of Software Design).
//
// Refactored structure:
//   run_dd()          — thin orchestrator (open → skip → open → copy → flush → finish)
//   open_input()      — open input source (file / compressed / stdin)
//   skip_input()      — discard skip_bytes from input
//   compute_seek_bytes() — calculate output seek offset
//   open_output()     — open output target (device / file / stdout) + volume locks
//   CopyParams        — precomputed loop parameters (from Settings, computed once)
//   record_output_stats() — unified full/partial record counting (was duplicated 4×)
//   copy_loop()       — main read-convert-write loop
//   flush_remaining() — flush accumulated/pending data at EOF
//   finish_dd()        — flush, refresh, stats, verify (unchanged)

// ===== Input opening =====

/// Open the input source: file, compressed file, or stdin.
/// Regular files use WindowsBlockDevice::open_file_read, which has a built-in
/// 8MB read-ahead buffer — eliminating the extra BufReader copy layer.
#[cfg(windows)]
fn open_input(s: &Settings, prog: &str, _if_name: &str) -> Result<Box<dyn Read>, String> {
    if let Some(ref if_path) = s.if_path {
        if s.decompress {
            let info = detect::detect_format(if_path);
            let (reader, _tmp) = detect::open_image_reader(if_path, &info.format)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, if_path, e))?;
            Ok(reader)
        } else {
            // Regular file — use WindowsBlockDevice with built-in 8MB read-ahead.
            // This replaces the previous BufReader(8MB) + File combo, eliminating
            // one copy layer. The read-ahead buffer handles small bs= sizes
            // efficiently (one ReadFile per 8MB, not per 512 bytes).
            let dev = WindowsBlockDevice::open_file_read(if_path)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, if_path, e))?;
            Ok(Box::new(dev))
        }
    } else {
        Ok(Box::new(std::io::stdin()))
    }
}

#[cfg(not(windows))]
fn open_input(s: &Settings, prog: &str, _if_name: &str) -> Result<Box<dyn Read>, String> {
    if let Some(ref if_path) = s.if_path {
        let file = detect::open_file_sequential(if_path)
            .map_err(|e| format!("{}: failed to open '{}': {}", prog, if_path, e))?;
        Ok(Box::new(std::io::BufReader::with_capacity(8 * 1024 * 1024, file)))
    } else {
        Ok(Box::new(std::io::stdin()))
    }
}

// ===== Input skip =====

/// Skip `skip_bytes` bytes from the input ( honoring conv=noerror ).
fn skip_input(s: &Settings, input: &mut Box<dyn Read>, prog: &str, if_name: &str) -> Result<(), String> {
    let skip_is_bytes = s.iflag.contains(&IoFlag::SkipBytes);
    let skip_bytes: u64 = match s.skip {
        Some(Count::Bytes(b)) => b,
        Some(Count::Blocks(n)) if skip_is_bytes => n,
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
                    eprintln!("{}: error reading '{}': {}", prog, if_name, e);
                    continue;
                }
                Err(e) => return Err(format!("{}: failed to read '{}': {}", prog, if_name, e)),
            }
        }
    }
    Ok(())
}

// ===== Output seek computation =====

/// Compute output seek offset in bytes.
fn compute_seek_bytes(s: &Settings) -> u64 {
    let seek_is_bytes = s.oflag.contains(&IoFlag::SeekBytes);
    match s.seek {
        Some(Count::Bytes(b)) => b,
        Some(Count::Blocks(n)) if seek_is_bytes => n,
        Some(Count::Blocks(n)) => n * s.obs,
        None => 0,
    }
}

// ===== Output opening =====

/// Open the output target (device, file, or stdout).
/// Returns (OutputTarget, volume_lock_guards) — guards must stay alive
/// for the entire write duration to prevent Windows from remounting volumes.
#[cfg(windows)]
fn open_output(
    s: &Settings,
    of_is_device: bool,
    seek_bytes: u64,
    oflag_write_through: bool,
    oflag_append: bool,
    prog: &str,
) -> Result<(OutputTarget, Vec<volume::VolumeLockGuard>), String> {
    if let Some(ref of_path) = s.of_path {
        if of_is_device {
            let (canonical, disk_idx, is_physical) = volume::resolve_device_path(of_path)?;
            if is_physical {
                // Lock + dismount all volumes on the target disk before writing.
                let mountpoints: Vec<String> = if let Some(_idx) = disk_idx {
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
                let guards = volume::prepare_disk_for_write(&canonical, &mountpoints)?;
                let mode = OpenMode::ReadWrite; // need read for verify
                let mut dev = WindowsBlockDevice::open(&canonical, mode, oflag_write_through)
                    .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)
                        .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
                }
                Ok((OutputTarget::Device(dev), guards))
            } else {
                // Volume-level write (e.g. "\\.\E:" — a specific partition volume)
                let guards = volume::prepare_volume_for_write(&canonical)?;
                let mut dev = WindowsBlockDevice::open(&canonical, OpenMode::WriteOnly, oflag_write_through)
                    .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)
                        .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
                }
                Ok((OutputTarget::Device(dev), guards))
            }
        } else {
            // Regular file output
            let notrunc = s.conv.contains(&Conv::Notrunc) || oflag_append;
            let excl = s.conv.contains(&Conv::Excl);
            let nocreat = s.conv.contains(&Conv::Nocreat);
            let mut dev = WindowsBlockDevice::open_file_write_opts(of_path, notrunc, excl, nocreat)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
            if oflag_append {
                use std::io::Seek;
                Seek::seek(&mut dev, SeekFrom::End(0)).ok();
            } else if seek_bytes > 0 {
                dev.seek(seek_bytes)
                    .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
            }
            Ok((OutputTarget::Device(dev), Vec::new()))
        }
    } else {
        Ok((OutputTarget::Stdout(std::io::stdout()), Vec::new()))
    }
}

// ===== Copy parameters (computed once from Settings) =====

struct CopyParams {
    ibs: usize,
    obs: usize,
    cbs: usize,
    twobufs: bool,
    has_conv: bool,
    need_swap: bool,
    need_lcase: bool,
    need_ucase: bool,
    need_sync: bool,
    need_noerror: bool,
    need_char_conv: bool,
    need_block: bool,
    need_unblock: bool,
    need_sparse: bool,
    fullblock: bool,
    max_blocks: Option<u64>,
    max_bytes: Option<u64>,
    buf_size: usize,
    progress_interval: std::time::Duration,
}

impl CopyParams {
    fn from_settings(s: &Settings) -> Self {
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
fn read_one_block(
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
fn process_block_unblock<'a>(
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
fn write_output(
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
fn copy_loop(
    s: &Settings,
    p: &CopyParams,
    stats: &mut Stats,
    prog: &str,
    input: &mut Box<dyn Read>,
    output: &mut OutputTarget,
    if_name: &str,
    of_path_str: &str,
) -> Result<CopyLoopState, String> {
    let ibs = p.ibs;
    let obs = p.obs;

    let mut read_buf = vec![0u8; p.buf_size];
    let mut conv_buf = vec![0u8; p.buf_size];

    // TWOBUFS: accumulation buffer for ibs<obs case
    let mut accum_buf: Vec<u8> = if p.twobufs && ibs != obs {
        vec![0u8; obs]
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
        if process_signals(s, stats, prog) {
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

struct CopyLoopState {
    accum_buf: Vec<u8>,
    accum_len: usize,
    conv_pending: Vec<u8>,
}

// ===== Flush remaining data at EOF =====

#[cfg(windows)]
fn flush_remaining(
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

// ===== Orchestrator =====

#[cfg(windows)]
fn run_dd(s: &Settings, stats: &mut Stats, prog: &str) -> Result<(), String> {
    // --- Open input ---
    let if_name = s.if_path.as_deref().unwrap_or("standard input");
    let mut input = open_input(s, prog, if_name)?;

    // --- Skip input blocks ---
    skip_input(s, &mut input, prog, if_name)?;

    // --- Open output ---
    let of_is_device = s.of_path.as_ref().map(|p| volume::is_device_path(p)).unwrap_or(false);
    let seek_bytes = compute_seek_bytes(s);
    let oflag_write_through = s.oflag.contains(&IoFlag::Dsync)
        || s.oflag.contains(&IoFlag::Sync)
        || s.conv.contains(&Conv::Fsync)
        || s.conv.contains(&Conv::Fdatasync);
    let oflag_append = s.oflag.contains(&IoFlag::Append);

    // vol_guards must outlive `output` (Rust drops in reverse declaration order).
    // We assign inside a block, then hold a reference to prevent early drop.
    let vol_guards: Vec<volume::VolumeLockGuard>;
    let mut output: OutputTarget;
    {
        let (out, guards) = open_output(s, of_is_device, seek_bytes, oflag_write_through, oflag_append, prog)?;
        output = out;
        vol_guards = guards;
    }
    let _ = &vol_guards; // keep volume locks alive until function returns

    // --- Compute copy parameters ---
    let params = CopyParams::from_settings(s);
    let of_path_str = s.of_path.as_deref().unwrap_or("stdout");

    // --- Main copy loop ---
    let loop_state = copy_loop(s, &params, stats, prog, &mut input, &mut output, if_name, of_path_str)?;

    // --- Flush remaining data ---
    flush_remaining(&params, stats, prog, &mut output, of_path_str, loop_state)?;

    // --- Finish: flush, refresh, stats, verify ---
    finish_dd(s, stats, prog, &mut output, of_is_device)
}

#[cfg(not(windows))]
fn run_dd(_s: &Settings, _stats: &mut Stats, _prog: &str) -> Result<(), String> {
    Err("windd requires Windows".to_string())
}

/// Write context — bundles error-formatting params for write operations.
/// `bytes_copied` is passed to `write_chunk` separately to avoid holding
/// a long-lived mutable borrow that would conflict with other `stats` uses.
#[cfg(windows)]
struct WriteContext<'a> {
    output: &'a mut OutputTarget,
    sparse: bool,
    prog: &'a str,
    of_path: &'a str,
}

impl<'a> WriteContext<'a> {
    /// Write a chunk to output, handling conv=sparse by seeking past all-NUL blocks.
    fn write_chunk(&mut self, chunk: &[u8], bytes_copied: &mut u64) -> Result<(), String> {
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

fn finish_dd(
    s: &Settings,
    stats: &mut Stats,
    prog: &str,
    #[cfg(windows)] output: &mut OutputTarget,
    #[cfg(not(windows))] output: &mut Box<dyn Write>,
    of_is_device: bool,
) -> Result<(), String> {
    // Flush output
    if let Err(e) = output.flush() {
        return Err(format!("{}: closing output file '{}': {}", prog, s.of_path.as_deref().unwrap_or("stdout"), e));
    }

    // For conv=sparse on regular files: set the final file size.
    // Sparse seeks create a hole in the file, but on Windows the file
    // size only grows when actual data is written. If the entire output
    // was sparse (all-NUL), the file would be 0 bytes. SetEndOfFile
    // extends it to the correct size, filling the hole with zeros.
    #[cfg(windows)]
    if s.conv.contains(&Conv::Sparse) {
        output.finalize_sparse_size(stats.bytes_copied)?;
    }

    // For block devices, refresh partition table
    if of_is_device {
        if let Some(ref of_path) = s.of_path {
            let (canonical, _, _) = volume::resolve_device_path(of_path)?;
            volume::refresh_disk_properties(&canonical);
        }
    }

    // Final statistics (to stderr, like GNU dd)
    print_stats(s, stats, prog, false);

    // Verify (non-standard extension)
    if s.verify && s.of_path.is_some() {
        eprintln!("{}: verifying...", prog);
        verify_output(s)?;
        eprintln!("{}: verification passed", prog);
    }

    Ok(())
}

// ===== Statistics printing (GNU dd compatible format) =====

fn print_stats(s: &Settings, stats: &mut Stats, prog: &str, is_progress: bool) {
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

fn print_progress(stats: &mut Stats, max_bytes: Option<u64>, _prog: &str, _is_progress: bool) {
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

// ===== Verify (non-standard --verify extension) =====

fn verify_output(s: &Settings) -> Result<(), String> {
    let if_path = s.if_path.as_ref().ok_or("cannot verify without if=")?;
    let of_path = s.of_path.as_ref().ok_or("cannot verify without of=")?;

    let of_is_device = volume::is_device_path(of_path);
    let (canonical, _, _) = volume::resolve_device_path(of_path)?;

    // Open input reader — reuse open_input for consistency with the main copy path.
    let if_name = if_path.as_str();
    let mut input = open_input(s, "windd", if_name)?;

    // Open output device for reading
    let mut target: WindowsBlockDevice = if of_is_device {
        WindowsBlockDevice::open(&canonical, OpenMode::ReadOnly, false)
            .map_err(|e| format!("{}: failed to open '{}': {}", "windd", of_path, e))?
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
            Err(e) => return Err(format!("verify: failed to read '{}': {}", if_path, e)),
        };

        // Read from device
        match target.read(&mut disk_buf[..n]) {
            Ok(m) if m == n => {}
            Ok(m) => return Err(format!("verify: short read at offset {}: expected {}, got {}", offset, n, m)),
            Err(e) => return Err(format!("verify: failed to read '{}': {}", of_path, e)),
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
