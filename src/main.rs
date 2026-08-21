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

mod args;
mod block_device;
mod common;
mod conv_tables;
mod copy;
mod dd;
mod detect;
mod drive;
mod error;
mod flasher;
mod io;
mod stats;
mod volume;
mod win32;

use dd::{install_signal_handlers, prog_name_static, run_dd, setup_console_utf8};

fn main() {
    setup_console_utf8();
    install_signal_handlers();

    let prog = prog_name_static();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let settings = match args::parse_args(args, prog) {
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

    let mut stats = stats::Stats::new();
    if let Err(e) = run_dd(&settings, &mut stats, prog) {
        // GNU dd: if progress was printed, add a newline first
        if stats.progress_printed {
            eprintln!();
        }
        eprintln!("{}", e);
        std::process::exit(1);
    }
}
