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
use std::io::{Read, Write, SeekFrom};
use std::time::Instant;

// ===== Program name detection =====
//
// When invoked as "dd.exe" (alias created by windd_setup), behave exactly like
// GNU dd: use "dd" as program name in all messages. Otherwise use "windd".

#[allow(dead_code)]
fn prog_name_static() -> &'static str {
    static mut NAME: Option<&'static str> = None;
    static INIT: std::sync::Once = std::sync::Once::new();
    unsafe {
        INIT.call_once(|| {
            let exe = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
                .unwrap_or_default();
            let n: &'static str = if exe == "dd.exe" || exe == "dd" {
                "dd"
            } else {
                "windd"
            };
            NAME = Some(n);
        });
        NAME.unwrap_or("windd")
    }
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

static MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
static mut INTERRUPT_SIGNAL: i32 = 0;
static mut INFO_SIGNAL_COUNT: i32 = 0;

extern "system" fn console_ctrl_handler(ctrl_type: u32) -> windows::Win32::Foundation::BOOL {
    match ctrl_type {
        0 => { // CTRL_C_EVENT
            unsafe { INTERRUPT_SIGNAL = 1; }
            // Prevent the default "terminate process" behavior
            windows::Win32::Foundation::TRUE
        }
        1 => { // CTRL_BREAK_EVENT — treat as SIGUSR1 (print stats, continue)
            unsafe { INFO_SIGNAL_COUNT += 1; }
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
    let _guard = MUTEX.lock().unwrap();
    unsafe {
        let interrupt = INTERRUPT_SIGNAL;
        let infos = INFO_SIGNAL_COUNT;
        if infos > 0 {
            INFO_SIGNAL_COUNT = 0;
        }
        drop(_guard);

        if infos > 0 || interrupt > 0 {
            print_stats(s, stats, prog, true);
        }

        if interrupt > 0 {
            return true;
        }
    }
    false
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
            let n: f64 = num_str.parse().map_err(|_| format!("invalid number: '{}'", s))?;
            return Ok((n * mult as f64) as u64);
        }
    }

    // No suffix — plain number
    s.parse::<u64>().map_err(|_| format!("invalid number: '{}'", s))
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
    // Track whether bs= was explicitly set (affects TWOBUFS semantics)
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
                    settings.bs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                    if settings.bs == 0 {
                        return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
                    }
                    settings.ibs = settings.bs;
                    settings.obs = settings.bs;
                    settings.bs_explicit = true;
                }
                "ibs" => {
                    if settings.bs_explicit {
                        // GNU dd: bs= takes precedence, no warning printed
                        settings.ibs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                        if settings.ibs == 0 {
                            return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
                        }
                    } else {
                        settings.ibs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                        if settings.ibs == 0 {
                            return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
                        }
                    }
                }
                "obs" => {
                    if settings.bs_explicit {
                        // GNU dd: bs= takes precedence, no warning printed
                        settings.obs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                        if settings.obs == 0 {
                            return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
                        }
                    } else {
                        settings.obs = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
                        if settings.obs == 0 {
                            return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
                        }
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

// ===== dd core copy logic =====

fn run_dd(s: &Settings, stats: &mut Stats, prog: &str) -> Result<(), String> {
    // --- Open input ---
    let if_name = s.if_path.as_deref().unwrap_or("standard input");
    let mut input: Box<dyn Read> = if let Some(ref if_path) = s.if_path {
        if s.decompress {
            let info = detect::detect_format(if_path);
            let (reader, _tmp) = detect::open_image_reader(if_path, &info.format)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, if_path, e))?;
            reader
        } else {
            // Regular file — use sequential read with BufReader for
            // small block sizes.  Without BufReader, bs=512 means one
            // syscall per read() call (millions of calls for a 4GB ISO).
            let file = detect::open_file_sequential(if_path)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, if_path, e))?;
            Box::new(std::io::BufReader::with_capacity(8 * 1024 * 1024, file))
        }
    } else {
        Box::new(std::io::stdin())
    };

    // --- Skip input blocks ---
    // iflag=skip_bytes: skip value is in bytes, not blocks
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

    // --- Open output ---
    let of_is_device = s.of_path.as_ref().map(|p| volume::is_device_path(p)).unwrap_or(false);
    let oflag_write_through = s.oflag.contains(&IoFlag::Dsync)
        || s.oflag.contains(&IoFlag::Sync)
        || s.conv.contains(&Conv::Fsync)
        || s.conv.contains(&Conv::Fdatasync);
    let oflag_append = s.oflag.contains(&IoFlag::Append);

    // --- Seek output blocks (computed early so we can seek before boxing) ---
    // oflag=seek_bytes: seek value is in bytes, not blocks
    let seek_is_bytes = s.oflag.contains(&IoFlag::SeekBytes);
    let seek_bytes: u64 = match s.seek {
        Some(Count::Bytes(b)) => b,
        Some(Count::Blocks(n)) if seek_is_bytes => n,
        Some(Count::Blocks(n)) => n * s.obs,
        None => 0,
    };

    // Determine if we need TWOBUFS (separate input/output buffers)
    // GNU dd: if bs= is NOT specified, use C_TWOBUFS (aggregate partial reads to obs)
    let twobufs = !s.bs_explicit
        || s.conv.contains(&Conv::Ascii)
        || s.conv.contains(&Conv::Ebcdic)
        || s.conv.contains(&Conv::Ibm)
        || s.conv.contains(&Conv::Block)
        || s.conv.contains(&Conv::Unblock)
        || s.conv.contains(&Conv::Lcase)
        || s.conv.contains(&Conv::Ucase)
        || s.conv.contains(&Conv::Swab);

    let need_sparse = s.conv.contains(&Conv::Sparse);
    let need_char_conv = s.conv.contains(&Conv::Ascii)
        || s.conv.contains(&Conv::Ebcdic)
        || s.conv.contains(&Conv::Ibm);
    let need_block = s.conv.contains(&Conv::Block);
    let need_unblock = s.conv.contains(&Conv::Unblock);

    let fullblock = s.iflag.contains(&IoFlag::Fullblock);

    // We need to hold volume lock guards alive for the entire duration of the
    // write.  Since the guards must outlive the `output` handle, we declare
    // them here and assign inside the if-block.  On non-Windows this is just
    // an empty Vec<()>.
    #[cfg(windows)]
    #[allow(unused_assignments)]
    let _vol_guards: Vec<volume::VolumeLockGuard>;
    #[cfg(not(windows))]
    #[allow(unused_assignments)]
    let _vol_guards: Vec<()>;

    let mut output: Box<dyn Write> = if let Some(ref of_path) = s.of_path {
        if of_is_device {
            // Resolve device path (e.g. "E:" → "\\.\PhysicalDriveN")
            let (canonical, disk_idx, is_physical) = volume::resolve_device_path(of_path)?;

            if is_physical {
                // Lock + dismount all volumes on the target disk before writing.
                // Dismount is required: without it, writing the first block
                // overwrites the partition table, and Windows auto-removes the
                // volume, causing subsequent writes to fail with ACCESS_DENIED.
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

                _vol_guards = volume::prepare_disk_for_write(&canonical, &mountpoints)?;

                let mode = OpenMode::ReadWrite; // need read for verify
                let mut dev = WindowsBlockDevice::open(&canonical, mode, oflag_write_through)
                    .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)
                        .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
                }
                Box::new(dev)
            } else {
                // Volume-level write (e.g. "\\.\E:" — a specific partition volume)
                // Lock + dismount the volume before writing.
                _vol_guards = volume::prepare_volume_for_write(&canonical)?;
                let mut dev = WindowsBlockDevice::open(&canonical, OpenMode::WriteOnly, oflag_write_through)
                    .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)
                        .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
                }
                Box::new(dev)
            }
        } else {
            // Regular file output
            #[cfg(windows)]
            { _vol_guards = Vec::new(); }
            let notrunc = s.conv.contains(&Conv::Notrunc) || oflag_append;
            let excl = s.conv.contains(&Conv::Excl);
            let nocreat = s.conv.contains(&Conv::Nocreat);
            let mut dev = WindowsBlockDevice::open_file_write_opts(of_path, notrunc, excl, nocreat)
                .map_err(|e| format!("{}: failed to open '{}': {}", prog, of_path, e))?;
            if oflag_append {
                // Seek to end for append mode
                use std::io::Seek;
                Seek::seek(&mut dev, SeekFrom::End(0)).ok();
            } else if seek_bytes > 0 {
                dev.seek(seek_bytes)
                    .map_err(|e| format!("{}: failed to seek '{}': {}", prog, of_path, e))?;
            }
            Box::new(dev)
        }
    } else {
        #[cfg(windows)]
        { _vol_guards = Vec::new(); }
        Box::new(std::io::stdout())
    };

    // --- Main copy loop ---
    let ibs = s.ibs as usize;
    let obs = s.obs as usize;
    let cbs = s.cbs as usize;
    let has_conv = !s.conv.is_empty();
    let need_swap = s.conv.contains(&Conv::Swab);
    let need_lcase = s.conv.contains(&Conv::Lcase);
    let need_ucase = s.conv.contains(&Conv::Ucase);
    let need_sync = s.conv.contains(&Conv::Sync);
    let need_noerror = s.conv.contains(&Conv::NoError);
    let of_path_str = s.of_path.as_deref().unwrap_or("stdout");

    // Use the larger of ibs and obs for the buffer when twobufs
    // Otherwise use ibs (= obs = bs)
    let buf_size = if twobufs { std::cmp::max(ibs, obs) } else { ibs };
    let mut read_buf = vec![0u8; buf_size];
    let mut conv_buf = vec![0u8; buf_size]; // buffer for conv output

    // TWOBUFS: accumulation buffer for ibs<obs case
    // When twobufs and ibs != obs, we accumulate input to obs-sized output blocks
    let mut accum_buf: Vec<u8> = if twobufs && ibs != obs {
        vec![0u8; obs]
    } else {
        Vec::new()
    };
    let mut accum_len: usize = 0;

    // Persistent conversion buffer for block/unblock: records can span
    // multiple ibs reads. We keep unprocessed data here between iterations.
    let mut conv_pending: Vec<u8> = Vec::new();

    let progress_interval = std::time::Duration::from_millis(1000); // GNU dd: 1 second

    // Count limit
    // iflag=count_bytes: count value is in bytes, not blocks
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

    loop {
        // Check count limit
        if let Some(max) = max_blocks {
            if stats.blocks_copied >= max { break; }
        }

        // Read one input block
        let target_read = if let Some(max) = max_bytes {
            std::cmp::min(ibs, (max - stats.bytes_copied) as usize) as usize
        } else {
            ibs
        };
        if target_read == 0 { break; }

        // Check for pending signals
        if process_signals(s, stats, prog) {
            // Interrupt received — flush pending writes before exiting.
            // Without this, data in the 4MB write-coalescing buffer is lost.
            let _ = output.flush();
            // Refresh partition table for block devices
            if of_is_device {
                if let Some(ref of_path) = s.of_path {
                    if let Ok((canonical, _, _)) = volume::resolve_device_path(of_path) {
                        volume::refresh_disk_properties(&canonical);
                    }
                }
            }
            std::process::exit(1);
        }

        let n_read = if fullblock {
            // iflag=fullblock: accumulate full blocks
            let mut total = 0;
            loop {
                match input.read(&mut read_buf[total..target_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        total += n;
                        if total >= target_read { break; }
                    }
                    Err(e) if need_noerror => {
                        eprintln!("{}: error reading '{}': {}", prog, if_name, e);
                        if need_sync {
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
                    Ok(0) => {
                        // EOF — break with 0 to signal EOF
                        break 0usize;
                    }
                    Ok(n) => break n,
                    Err(e) if need_noerror => {
                        eprintln!("{}: error reading '{}': {}", prog, if_name, e);
                        if need_sync {
                            for b in &mut read_buf[..target_read] { *b = 0; }
                            break target_read;
                        }
                        continue;
                    }
                    Err(e) => return Err(format!("{}: failed to read '{}': {}", prog, if_name, e)),
                }
            }
        };

        if n_read == 0 {
            // EOF (from fullblock path) — break to flush accumulated data
            break;
        }

        // Record stats: full vs partial read
        if n_read == ibs {
            stats.records_in_full += 1;
        } else {
            stats.records_in_partial += 1;
        }

        // sync: pad to ibs with NULs (or spaces if block/unblock)
        let effective_len = if need_sync && n_read < ibs {
            let pad_byte = if need_block || need_unblock {
                b' ' // space
            } else {
                0u8 // NUL
            };
            for b in &mut read_buf[n_read..ibs] { *b = pad_byte; }
            ibs
        } else {
            n_read
        };

        // Apply conv conversions (except block/unblock which is handled separately)
        let data: &[u8] = if has_conv {
            conv_buf[..effective_len].copy_from_slice(&read_buf[..effective_len]);
            let data = &mut conv_buf[..effective_len];

            if need_swap {
                let len = data.len() & !1; // even pairs only
                for i in (0..len).step_by(2) {
                    data.swap(i, i + 1);
                }
            }
            if need_char_conv {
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
            &conv_buf[..effective_len]
        } else {
            &read_buf[..effective_len]
        };

        // --- Handle conv=block / conv=unblock ---
        // GNU dd uses a persistent conversion buffer: records can span
        // multiple ibs reads. We accumulate unprocessed data in conv_pending
        // and only emit complete records (block) or cbs-sized chunks (unblock).
        let final_data: Vec<u8> = if need_block {
            // Append new data to pending buffer
            conv_pending.extend_from_slice(data);
            // Process complete records (delimited by \n)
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
            // Keep unprocessed trailing data for next iteration
            conv_pending = conv_pending[last_emit..].to_vec();
            out
        } else if need_unblock {
            // unblock: process cbs-sized chunks, replace trailing spaces with \n
            conv_pending.extend_from_slice(data);
            let mut out = Vec::with_capacity(conv_pending.len());
            let mut pos = 0;
            // Only process complete cbs-sized chunks, keep remainder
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
            // Keep unprocessed trailing data
            conv_pending = conv_pending[pos..].to_vec();
            out
        } else {
            data.to_vec()
        };

        // --- Write to output ---
        if twobufs && ibs != obs && !need_block && !need_unblock {
            // TWOBUFS path: accumulate to obs-sized output blocks
            let mut src_pos = 0;
            while src_pos < final_data.len() {
                let space = obs - accum_len;
                let take = std::cmp::min(space, final_data.len() - src_pos);
                accum_buf[accum_len..accum_len + take]
                    .copy_from_slice(&final_data[src_pos..src_pos + take]);
                accum_len += take;
                src_pos += take;

                // When we have a full obs block, write it out
                while accum_len >= obs {
                    let chunk = &accum_buf[..obs];
                    write_output_chunk(
                        &mut output, chunk, need_sparse,
                        &mut stats.bytes_copied, prog, of_path_str,
                    )?;
                    // Record output stats
                    stats.records_out_full += 1;
                    // Shift remaining data
                    if accum_len > obs {
                        let leftover = accum_len - obs;
                        accum_buf.copy_within(obs..obs + leftover, 0);
                        accum_len = leftover;
                    } else {
                        accum_len = 0;
                    }
                }
            }
        } else if twobufs && (need_block || need_unblock) {
            // Block/unblock already produces cbs-sized records;
            // write them directly as obs-sized (cbs=obs typically)
            let mut src_pos = 0;
            while src_pos < final_data.len() {
                let to_write = std::cmp::min(obs, final_data.len() - src_pos);
                let chunk = &final_data[src_pos..src_pos + to_write];
                write_output_chunk(
                    &mut output, chunk, need_sparse,
                    &mut stats.bytes_copied, prog, of_path_str,
                )?;
                if to_write == obs {
                    stats.records_out_full += 1;
                } else {
                    stats.records_out_partial += 1;
                }
                src_pos += to_write;
            }
        } else {
            // Non-twobufs path or bs=ibs=obs: write what we read
            let write_chunk = if twobufs { obs } else { final_data.len() };
            let mut written_total = 0;
            while written_total < final_data.len() {
                let to_write = std::cmp::min(write_chunk, final_data.len() - written_total);
                let chunk = &final_data[written_total..written_total + to_write];
                write_output_chunk(
                    &mut output, chunk, need_sparse,
                    &mut stats.bytes_copied, prog, of_path_str,
                )?;
                written_total += to_write;
            }
            if written_total == obs {
                stats.records_out_full += 1;
            } else {
                stats.records_out_partial += 1;
            }
        }

        stats.blocks_copied += 1;

        // Progress output
        if s.status == StatusLevel::Progress {
            if stats.last_progress.elapsed() >= progress_interval {
                print_progress(stats, max_bytes, prog, true);
                stats.last_progress = Instant::now();
            }
        }
    }

    // Handle remaining accumulated data (TWOBUFS partial block at EOF)
    if accum_len > 0 {
        let chunk = &accum_buf[..accum_len];
        write_output_chunk(
            &mut output, chunk, need_sparse,
            &mut stats.bytes_copied, prog, of_path_str,
        )?;
        if accum_len == obs {
            stats.records_out_full += 1;
        } else {
            stats.records_out_partial += 1;
        }
    }

    // Handle remaining block/unblock data at EOF
    if !conv_pending.is_empty() {
        let final_data: Vec<u8> = if need_block {
            // Flush remaining data as a final padded record
            let mut out = Vec::with_capacity(cbs);
            let record = &conv_pending[..];
            if record.len() >= cbs {
                out.extend_from_slice(&record[..cbs]);
            } else {
                out.extend_from_slice(record);
                out.resize(out.len() + (cbs - record.len()), b' ');
            }
            out
        } else if need_unblock {
            // Flush remaining data as a final unblock record
            let mut out = Vec::with_capacity(cbs);
            let chunk = &conv_pending[..];
            let mut last_non_space = 0;
            for (j, &b) in chunk.iter().enumerate() {
                if b != b' ' { last_non_space = j + 1; }
            }
            out.extend_from_slice(&chunk[..last_non_space]);
            out.push(b'\n');
            out
        } else {
            conv_pending.clone()
        };
        // Write the flushed data
        let write_chunk = if twobufs { obs } else { final_data.len() };
        let mut written_total = 0;
        while written_total < final_data.len() {
            let to_write = std::cmp::min(write_chunk, final_data.len() - written_total);
            let chunk = &final_data[written_total..written_total + to_write];
            write_output_chunk(
                &mut output, chunk, need_sparse,
                &mut stats.bytes_copied, prog, of_path_str,
            )?;
            written_total += to_write;
        }
        if !twobufs {
            if written_total == obs {
                stats.records_out_full += 1;
            } else {
                stats.records_out_partial += 1;
            }
        }
    }

    finish_dd(s, stats, prog, &mut output, of_is_device)
}

/// Write a chunk to output, handling conv=sparse by seeking past all-NUL blocks.
fn write_output_chunk(
    output: &mut Box<dyn Write>,
    chunk: &[u8],
    sparse: bool,
    bytes_copied: &mut u64,
    prog: &str,
    of_path: &str,
) -> Result<(), String> {
    if sparse && is_nul(chunk) {
        // Skip all-NUL block: advance output position by seeking
        // For WindowsBlockDevice (which implements Seek), this works.
        // For stdout (no Seek), we must write the NULs.
        use std::io::Seek;
        let seekable: Option<&mut dyn Seek> = None; // Box<dyn Write> can't downcast to Seek
        // Since we can't downcast, use a different approach: write zeros.
        // For raw devices, the Write impl already handles sector alignment.
        // This is a limitation: sparse optimization works only when output is a file/device.
        // For correctness, we write the NUL block. Performance is slightly worse but correct.
        let _ = seekable;
        let _ = prog;
        // Write zeros (sparse seek not possible through trait object)
        match output.write(chunk) {
            Ok(n) if n > 0 => { *bytes_copied += n as u64; }
            Ok(_) => return Err(format!("{}: writing to '{}': No space left on device", prog, of_path)),
            Err(e) => return Err(format!("{}: writing to '{}': {}", prog, of_path, e)),
        }
    } else {
        match output.write(chunk) {
            Ok(n) if n > 0 => { *bytes_copied += n as u64; }
            Ok(_) => return Err(format!("{}: writing to '{}': No space left on device", prog, of_path)),
            Err(e) => return Err(format!("{}: writing to '{}': {}", prog, of_path, e)),
        }
    }
    Ok(())
}

/// conv=block: pad newline-terminated records with spaces to cbs size.
/// Each input record is delimited by newline. The newline is replaced,
/// and the record is padded with spaces to exactly cbs bytes.
/// If a record is longer than cbs, it is truncated to cbs.
#[allow(dead_code)]
fn conv_block(data: &[u8], cbs: usize) -> Vec<u8> {
    if cbs == 0 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut start = 0;
    for i in 0..data.len() {
        if data[i] == b'\n' {
            // Record from start..i
            let record = &data[start..i];
            if record.len() >= cbs {
                // Truncate to cbs
                out.extend_from_slice(&record[..cbs]);
            } else {
                // Pad with spaces to cbs
                out.extend_from_slice(record);
                out.resize(out.len() + (cbs - record.len()), b' ');
            }
            start = i + 1;
        }
    }
    // Handle trailing data after last newline
    if start < data.len() {
        let record = &data[start..];
        if record.len() >= cbs {
            out.extend_from_slice(&record[..cbs]);
        } else {
            out.extend_from_slice(record);
            out.resize(out.len() + (cbs - record.len()), b' ');
        }
    }
    out
}

/// conv=unblock: replace trailing spaces in cbs-sized records with a newline.
/// Input is processed in cbs-sized chunks. Trailing spaces in each chunk
/// are removed and replaced with a single newline.
#[allow(dead_code)]
fn conv_unblock(data: &[u8], cbs: usize) -> Vec<u8> {
    if cbs == 0 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0;
    while pos < data.len() {
        let end = std::cmp::min(pos + cbs, data.len());
        let chunk = &data[pos..end];
        // Find last non-space byte
        let mut last_non_space = 0;
        for (j, &b) in chunk.iter().enumerate() {
            if b != b' ' {
                last_non_space = j + 1;
            }
        }
        out.extend_from_slice(&chunk[..last_non_space]);
        out.push(b'\n');
        pos += cbs;
    }
    out
}

fn finish_dd(
    s: &Settings,
    stats: &mut Stats,
    prog: &str,
    output: &mut Box<dyn Write>,
    of_is_device: bool,
) -> Result<(), String> {
    // Flush output
    if let Err(e) = output.flush() {
        return Err(format!("{}: closing output file '{}': {}", prog, s.of_path.as_deref().unwrap_or("stdout"), e));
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

    // Open input reader
    let mut input: Box<dyn Read> = if s.decompress {
        let info = detect::detect_format(if_path);
        let (reader, _tmp) = detect::open_image_reader(if_path, &info.format)
            .map_err(|e| format!("{}: failed to open '{}': {}", "windd", if_path, e))?;
        reader
    } else {
        let file = detect::open_file_sequential(if_path)
            .map_err(|e| format!("{}: failed to open '{}': {}", "windd", if_path, e))?;
        Box::new(std::io::BufReader::with_capacity(8 * 1024 * 1024, file))
    };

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

#[allow(dead_code)]
fn is_nul(buf: &[u8]) -> bool {
    buf.iter().all(|&b| b == 0)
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
