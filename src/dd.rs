// dd.rs — orchestrator and signal handling for windd
//
// run_dd() is the thin top-level orchestrator:
//   open input → skip → open output → copy loop → flush → finish
//
// Signal handling: Ctrl+C (interrupt) and Ctrl+Break (SIGUSR1-like stats print)
// are wired via Windows SetConsoleCtrlHandler.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicI32, Ordering};

use crate::args::{Conv, IoFlag, Settings};
use crate::block_device::{OpenMode, WindowsBlockDevice};
use crate::copy::{copy_loop, flush_remaining, CopyParams};
use crate::error::DdError;
use crate::io::{compute_seek_bytes, open_input, open_output, skip_input, OutputTarget};
use crate::stats::{print_stats, Stats};
use crate::volume;

// ===== Program name detection =====
//
// When invoked as "dd.exe" (alias created by windd_setup), behave exactly like
// GNU dd: use "dd" as program name in all messages. Otherwise use "windd".

#[allow(dead_code)]
pub fn prog_name_static() -> &'static str {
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
pub fn setup_console_utf8() {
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
pub fn setup_console_utf8() {}

// ===== Signal handling (Windows) =====
//
// GNU dd catches SIGINT (Ctrl+C) and SIGINFO/SIGUSR1 to print stats.
// On Windows, we use SetConsoleCtrlHandler to catch CTRL_C_EVENT and
// CTRL_BREAK_EVENT. On Ctrl+C, we print stats then exit; on Ctrl+Break,
// we print stats and continue (matching GNU dd's SIGUSR1 behavior).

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
pub fn install_signal_handlers() {
    unsafe {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
}

#[cfg(not(windows))]
pub fn install_signal_handlers() {}

pub fn process_signals(s: &Settings, stats: &mut Stats, prog: &str) -> bool {
    // Returns true if we should exit (interrupt received)
    let interrupt = INTERRUPT_SIGNAL.load(Ordering::Relaxed);
    let infos = INFO_SIGNAL_COUNT.swap(0, Ordering::Relaxed);

    if infos > 0 || interrupt > 0 {
        print_stats(s, stats, prog, true);
    }

    interrupt > 0
}

// ===== Orchestrator =====

#[cfg(windows)]
pub fn run_dd(s: &Settings, stats: &mut Stats, prog: &str) -> Result<(), DdError> {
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
    let loop_state = copy_loop(
        s, &params, stats, prog, &mut input, &mut output, if_name, of_path_str,
        process_signals,
    )?;

    // --- Flush remaining data ---
    flush_remaining(&params, stats, prog, &mut output, of_path_str, loop_state)?;

    // --- Finish: flush, refresh, stats, verify ---
    finish_dd(s, stats, prog, &mut output, of_is_device)?;
    Ok(())
}

#[cfg(not(windows))]
pub fn run_dd(_s: &Settings, _stats: &mut Stats, _prog: &str) -> Result<(), DdError> {
    Err(DdError::UnsupportedPlatform)
}

// ===== Finish: flush, refresh, stats, verify =====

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
