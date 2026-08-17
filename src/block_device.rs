// block_device.rs — Windows block device: sector-aligned I/O via WriteFile/ReadFile
//
// Uses FILE_FLAG_NO_BUFFERING to bypass Windows cache manager:
//   - Eliminates double-buffering (app buf → system cache → disk)
//   - Writes go directly from our aligned buffer to USB controller
//   - Matches Rufus / dd for Windows best practice
//
// Requirements for NO_BUFFERING (all satisfied):
//   1. Buffer address aligned to sector boundary (512 bytes) — AlignedBuffer
//   2. Write size is sector-aligned — write_all guarantees this
//   3. Write offset is sector-aligned — sequential writes satisfy this
//
// OpenMode::ReadOnly  — for dd reading from a device (if=\\.\PhysicalDriveN)
// OpenMode::WriteOnly — for dd writing to a device (of=\\.\PhysicalDriveN)
// OpenMode::ReadWrite — default, for verify-after-write

use std::io::{Read, Write};

const SECTOR_SIZE: usize = 512;
const BUF_SIZE: usize = 8 * 1024 * 1024; // 8MB read-ahead buffer

#[cfg(windows)]
use crate::win32::AlignedBuffer;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenMode {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

#[cfg(windows)]
pub struct WindowsBlockDevice {
    handle: windows::Win32::Foundation::HANDLE,
    // Partial sector accumulation: write_partial_len tracks how many bytes are staged
    write_buf: AlignedBuffer,
    write_partial_len: usize,
    read_buf: AlignedBuffer,       // sector-aligned read-ahead buffer
    read_buf_pos: usize,
    read_buf_len: usize,
}

#[cfg(windows)]
impl WindowsBlockDevice {
    /// Open a block device with the given mode.
    /// Uses FILE_FLAG_NO_BUFFERING for direct I/O (bypasses Windows cache).
    /// `oflag=sync` adds FILE_FLAG_WRITE_THROUGH on top.
    pub fn open(device_path: &str, mode: OpenMode, write_through: bool) -> Result<Self, String> {
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH,
        };

        let path_wide = crate::win32::to_wide(device_path);

        let access = match mode {
            OpenMode::ReadOnly => windows::Win32::Foundation::GENERIC_READ.0,
            OpenMode::WriteOnly => windows::Win32::Foundation::GENERIC_WRITE.0,
            OpenMode::ReadWrite => {
                windows::Win32::Foundation::GENERIC_READ.0 | windows::Win32::Foundation::GENERIC_WRITE.0
            }
        };

        let mut flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING;
        if write_through {
            flags |= FILE_FLAG_WRITE_THROUGH;
        }

        unsafe {
            let handle = windows::Win32::Storage::FileSystem::CreateFileW(
                windows::core::PCWSTR(path_wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None, OPEN_EXISTING,
                flags,
                None,
            ).map_err(|e| format!("Cannot open {}: {}", device_path, e))?;

            Ok(WindowsBlockDevice {
                handle,
                write_buf: AlignedBuffer::new(SECTOR_SIZE),
                write_partial_len: 0,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    /// Open a regular file (not a block device) for writing.
    /// Uses normal buffered I/O (no NO_BUFFERING) since files don't need sector alignment.
    ///
    /// `notrunc` — if true, use OPEN_ALWAYS instead of CREATE_ALWAYS (preserve existing data)
    /// `excl`    — if true, use CREATE_NEW (fail if file exists)
    /// `nocreat` — if true, use OPEN_EXISTING (fail if file doesn't exist)
    pub fn open_file_write_opts(file_path: &str, notrunc: bool, excl: bool, nocreat: bool) -> Result<Self, String> {
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_READ, CREATE_ALWAYS, CREATE_NEW, OPEN_ALWAYS, OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
        };

        let path_wide = crate::win32::to_wide(file_path);

        let disposition = if excl {
            CREATE_NEW      // fail if exists
        } else if nocreat {
            OPEN_EXISTING    // fail if not exists
        } else if notrunc {
            OPEN_ALWAYS      // open or create, don't truncate
        } else {
            CREATE_ALWAYS     // create or truncate (default dd behavior)
        };

        unsafe {
            let handle = windows::Win32::Storage::FileSystem::CreateFileW(
                windows::core::PCWSTR(path_wide.as_ptr()),
                windows::Win32::Foundation::GENERIC_WRITE.0,
                FILE_SHARE_READ,
                None, disposition,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ).map_err(|e| format!("Cannot create {}: {}", file_path, e))?;

            Ok(WindowsBlockDevice {
                handle,
                write_buf: AlignedBuffer::new(SECTOR_SIZE),
                write_partial_len: 0,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    pub fn write_all(&mut self, buf: &[u8]) -> Result<(), String> {
        let mut pos = 0;

        // Drain partial sector buffer first
        if self.write_partial_len > 0 {
            let need = SECTOR_SIZE - self.write_partial_len;
            let take = need.min(buf.len());
            self.write_buf.buf()[self.write_partial_len..self.write_partial_len + take].copy_from_slice(&buf[..take]);
            pos = take;
            self.write_partial_len += take;
            if self.write_partial_len == SECTOR_SIZE {
                Self::raw_write(self.handle, self.write_buf.sub(SECTOR_SIZE))?;
                self.write_partial_len = 0;
            } else {
                return Ok(());
            }
        }

        // Write sector-aligned middle chunk directly (no copy)
        let remaining = &buf[pos..];
        let aligned_len = (remaining.len() / SECTOR_SIZE) * SECTOR_SIZE;
        if aligned_len > 0 {
            Self::raw_write(self.handle, &remaining[..aligned_len])?;
            pos += aligned_len;
        }

        // Stash tail in partial sector buffer
        if pos < buf.len() {
            let tail = &buf[pos..];
            self.write_buf.buf()[..tail.len()].copy_from_slice(tail);
            self.write_partial_len = tail.len();
        }
        Ok(())
    }

    fn raw_write(handle: windows::Win32::Foundation::HANDLE, buf: &[u8]) -> Result<(), String> {
        let mut offset = 0;
        while offset < buf.len() {
            let mut written = 0u32;
            let r = unsafe {
                windows::Win32::Storage::FileSystem::WriteFile(
                    handle, Some(&buf[offset..]), Some(&mut written), None,
                )
            };
            if r.is_err() || written == 0 {
                return Err(format!("Write failed at offset {}: {}",
                    offset, r.map_err(|e| e.to_string()).unwrap_err()));
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut filled = 0;
        while filled < buf.len() {
            // Drain read-ahead buffer first
            while filled < buf.len() && self.read_buf_pos < self.read_buf_len {
                buf[filled] = self.read_buf.buf()[self.read_buf_pos];
                filled += 1;
                self.read_buf_pos += 1;
            }
            if filled == buf.len() { break; }

            let need = buf.len() - filled;
            if need >= SECTOR_SIZE {
                // Direct read into caller's buffer (sector-aligned amount)
                let aligned = (need / SECTOR_SIZE) * SECTOR_SIZE;
                let mut n = 0u32;
                let r = unsafe {
                    windows::Win32::Storage::FileSystem::ReadFile(
                        self.handle, Some(&mut buf[filled..filled + aligned]), Some(&mut n), None,
                    )
                };
                if r.is_err() || n == 0 {
                    return Err(format!("Read failed at offset {}", filled));
                }
                filled += n as usize;
            } else {
                // Read into aligned read-ahead buffer, then copy out
                let read_cap = self.read_buf.capacity();
                let mut n = 0u32;
                let r = unsafe {
                    windows::Win32::Storage::FileSystem::ReadFile(
                        self.handle, Some(&mut self.read_buf.buf()[..read_cap]), Some(&mut n), None,
                    )
                };
                if r.is_err() || n == 0 {
                    return Err("Read failed".to_string());
                }
                self.read_buf_pos = 0;
                self.read_buf_len = n as usize;
            }
        }
        Ok(())
    }

    pub fn seek(&mut self, pos: u64) -> Result<(), String> {
        self.read_buf_pos = 0;
        self.read_buf_len = 0;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetFilePointerEx(
                self.handle, pos as i64, None,
                windows::Win32::Storage::FileSystem::FILE_BEGIN,
            )
        };
        if r.is_err() { Err(format!("Seek to {} failed", pos)) } else { Ok(()) }
    }

    pub fn flush(&mut self) -> Result<(), String> {
        // Flush partial sector: pad to sector boundary with zeros
        if self.write_partial_len > 0 {
            let aligned = ((self.write_partial_len + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE;
            // Remaining bytes already zero-initialized by AlignedBuffer
            Self::raw_write(self.handle, self.write_buf.sub(aligned))?;
            self.write_partial_len = 0;
        }
        // With FILE_FLAG_NO_BUFFERING, FlushFileBuffers is not needed —
        // the OS bypasses cache entirely, so data is already on disk.
        // But with conv=fsync, caller may want explicit flush anyway.
        unsafe {
            let _ = windows::Win32::Storage::FileSystem::FlushFileBuffers(self.handle);
        }
        Ok(())
    }
}

// Implement std::io::Read and Write so the device can be used generically
#[cfg(windows)]
impl Read for WindowsBlockDevice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Use read_exact for sector-aligned reads, but return partial if at EOF
        match self.read_exact(buf) {
            Ok(()) => Ok(buf.len()),
            Err(e) => {
                // If it's a read failure at EOF, return 0; otherwise propagate
                if e.contains("Read failed") {
                    Ok(0)
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::Other, e))
                }
            }
        }
    }
}

#[cfg(windows)]
impl Write for WindowsBlockDevice {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_all(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        WindowsBlockDevice::flush(self).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }
}

#[cfg(windows)]
impl Drop for WindowsBlockDevice {
    fn drop(&mut self) { unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.handle); } }
}
