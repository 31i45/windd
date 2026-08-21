// args.rs — argument parsing for windd
//
// Parses the standard Unix dd operand syntax (if=, of=, bs=, count=, skip=,
// seek=, status=, conv=, iflag=, oflag=) plus windd's non-standard extensions
// (--list, --verify, --decompress).

use crate::error::DdError;

// ===== Byte size suffix parser (GNU dd compatible) =====
//
// Suffix table (from GNU coreutils dd man page):
//   c=1  w=2  b=512
//   kB=1000  K=1024  KiB=1024
//   MB=1000000  M=1048576  MiB=1048576
//   GB/GiB  TB/TiB  PB/PiB  EB/EiB  Z/ZiB  Y/YiB  R/RiB  Q/QiB
//
// A trailing 'B' on numeric values (count=, skip=, seek=) means bytes, not blocks.

pub fn parse_size(s: &str) -> Result<u64, String> {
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
pub fn parse_size_nonzero(val: &str, prog: &str) -> Result<u64, String> {
    let size = parse_size(val).map_err(|e| format!("{}: {}", prog, e))?;
    if size == 0 {
        return Err(format!("{}: invalid number: '{}': Value too small for this data type", prog, val));
    }
    Ok(size)
}

// ===== Count/Skip/Seek: may have 'B' suffix meaning bytes =====

#[derive(Debug, Clone, Copy)]
pub enum Count {
    Blocks(u64),
    Bytes(u64),
}

pub fn parse_count(s: &str) -> Result<Count, String> {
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
pub enum StatusLevel {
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
pub enum Conv {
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

pub fn parse_conv(s: &str, prog: &str) -> Result<Vec<Conv>, String> {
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
pub enum IoFlag {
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

pub fn parse_flags(s: &str, prog: &str, is_input: bool) -> Result<Vec<IoFlag>, String> {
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
pub struct Settings {
    pub if_path: Option<String>,
    pub of_path: Option<String>,
    pub bs: u64,
    pub ibs: u64,
    pub obs: u64,
    pub cbs: u64,
    pub count: Option<Count>,
    pub skip: Option<Count>,
    pub seek: Option<Count>,
    pub status: StatusLevel,
    pub conv: Vec<Conv>,
    pub iflag: Vec<IoFlag>,
    pub oflag: Vec<IoFlag>,
    // Non-standard extensions
    pub list: bool,
    pub verify: bool,
    pub decompress: bool,
    // Track whether bs= was explicitly set.
    // When bs= is set, ibs==obs==bs, and GNU dd uses a single buffer (no TWOBUFS).
    // When bs= is NOT set, ibs and obs may differ, requiring TWOBUFS (separate
    // input/output buffers with accumulation).  Some conv= options also force
    // TWOBUFS regardless of bs=.
    pub bs_explicit: bool,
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

// ===== Help text =====

pub fn print_help(prog: &str) {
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

// ===== Argument parsing =====

pub fn parse_args(args: Vec<String>, prog: &str) -> Result<Settings, DdError> {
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
                        _ => return Err(format!("{}: unrecognized status level: '{}'", prog, val).into()),
                    };
                }
                "conv" => settings.conv = parse_conv(val, prog)?,
                "iflag" => settings.iflag = parse_flags(val, prog, true)?,
                "oflag" => settings.oflag = parse_flags(val, prog, false)?,
                // Aliases (GNU dd accepts these)
                "iseek" => settings.skip = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                "oseek" => settings.seek = Some(parse_count(val).map_err(|e| format!("{}: {}", prog, e))?),
                _ => return Err(format!("{}: unrecognized operand: '{}'", prog, arg).into()),
            }
        } else {
            return Err(format!("{}: unrecognized operand: '{}'", prog, arg).into());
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
