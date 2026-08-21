// io.rs — I/O open/close for windd
//
// Handles opening input sources (file / compressed / stdin), input skip,
// output seek computation, and opening output targets (device / file / stdout).
// Also defines OutputTarget — an enum wrapping either WindowsBlockDevice or
// stdout, needed because conv=sparse requires Seek which Box<dyn Write> cannot
// provide.

use std::io::{Read, SeekFrom, Write};

use crate::args::{Conv, Count, IoFlag, Settings};
use crate::block_device::{OpenMode, WindowsBlockDevice};
use crate::detect;
use crate::drive;
use crate::volume;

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
pub enum OutputTarget {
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
    pub fn try_sparse_seek(&mut self, n: u64) -> bool {
        match self {
            OutputTarget::Device(d) => d.seek_relative(n as i64).is_ok(),
            OutputTarget::Stdout(_) => false,
        }
    }

    /// Set the final file size (for conv=sparse on regular files).
    /// On a raw device this is a no-op. On a regular file, this calls
    /// SetEndOfFile to create the correct file size including holes.
    pub fn finalize_sparse_size(&mut self, size: u64) -> Result<(), String> {
        match self {
            OutputTarget::Device(d) if !d.is_raw_device() => d.set_file_size(size),
            _ => Ok(()),
        }
    }
}

// ===== Input opening =====

/// Open the input source: file, compressed file, or stdin.
/// Regular files use WindowsBlockDevice::open_file_read, which has a built-in
/// 8MB read-ahead buffer — eliminating the extra BufReader copy layer.
#[cfg(windows)]
pub fn open_input(s: &Settings, prog: &str, _if_name: &str) -> Result<Box<dyn Read>, String> {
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
pub fn open_input(s: &Settings, prog: &str, _if_name: &str) -> Result<Box<dyn Read>, String> {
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
pub fn skip_input(s: &Settings, input: &mut Box<dyn Read>, prog: &str, if_name: &str) -> Result<(), String> {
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
pub fn compute_seek_bytes(s: &Settings) -> u64 {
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
pub fn open_output(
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
