// block_device.rs — Windows block device I/O via WriteFile/ReadFile
//
// For raw devices (\\.\PhysicalDriveN, \\.\E:) we use:
//   FILE_FLAG_NO_BUFFERING  — bypass cache manager (no read-modify-write)
//   FILE_FLAG_WRITE_THROUGH — write through to disk (no OS write-behind)
//
// These flags require all I/O to be sector-aligned:
//   1. Buffer address aligned to 512 bytes (satisfied by AlignedBuffer)
//   2. Transfer size must be a multiple of sector size (512)
//   3. File offset must be sector-aligned (sequential writes satisfy this)
//
// For regular files we use normal buffered I/O (no alignment needed).
//
// Performance: NO_BUFFERING + WRITE_THROUGH on USB 3.0 flash gives
// 20-40 MB/s sustained write. Without it (buffered I/O), Windows
// cache manager does read-modify-write per sector, yielding ~1.5 MB/s.
//
// OpenMode::ReadOnly  — for dd reading from a device (if=\\.\PhysicalDriveN)
// OpenMode::WriteOnly — for dd writing to a device (of=\\.\PhysicalDriveN)
// OpenMode::ReadWrite — default, for verify-after-write

use std::io::{Read, Write, Seek, SeekFrom};

const SECTOR_SIZE: usize = 512;
const BUF_SIZE: usize = 4 * 1024 * 1024; // 4MB read-ahead / write-coalescing buffer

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
    /// When true, I/O must be sector-aligned (NO_BUFFERING active).
    /// When false (regular file), writes go directly without alignment.
    is_raw_device: bool,
    // Write-coalescing buffer: accumulates small writes into large chunks
    // before calling WriteFile.  With NO_BUFFERING, all writes must be
    // sector-aligned, so we round up to sector boundary on flush.
    write_buf: AlignedBuffer,
    write_partial_len: usize,
    // Read-ahead buffer: for sector-aligned reads into non-aligned caller buffers
    read_buf: AlignedBuffer,
    read_buf_pos: usize,
    read_buf_len: usize,
}

#[cfg(windows)]
impl WindowsBlockDevice {
    /// Open a block device with the given mode.
    /// Uses FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH for direct I/O.
    /// `oflag=sync` is always implied for raw devices.
    pub fn open(device_path: &str, mode: OpenMode, _write_through: bool) -> Result<Self, String> {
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

        // NO_BUFFERING + WRITE_THROUGH: bypass cache manager entirely.
        // This is the key to high-performance raw device I/O on Windows.
        let flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH;

        unsafe {
            let handle = windows::Win32::Storage::FileSystem::CreateFileW(
                windows::core::PCWSTR(path_wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None, OPEN_EXISTING,
                flags,
                None,
            ).map_err(|e| e.to_string())?;

            Ok(WindowsBlockDevice {
                handle,
                is_raw_device: true,
                write_buf: AlignedBuffer::new(BUF_SIZE),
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
            ).map_err(|e| e.to_string())?;

            Ok(WindowsBlockDevice {
                handle,
                is_raw_device: false,
                write_buf: AlignedBuffer::new(BUF_SIZE),
                write_partial_len: 0,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    pub fn write_all(&mut self, buf: &[u8]) -> Result<(), String> {
        // For regular files, write directly without sector alignment
        if !self.is_raw_device {
            return Self::raw_write(self.handle, buf);
        }

        // For raw devices with NO_BUFFERING: accumulate writes into the
        // aligned write buffer. When it fills up, write it out as a single
        // large aligned WriteFile call. On flush, pad to sector boundary.
        let mut pos = 0;
        while pos < buf.len() {
            let space = self.write_buf.capacity() - self.write_partial_len;
            let take = std::cmp::min(space, buf.len() - pos);
            self.write_buf.buf()[self.write_partial_len..self.write_partial_len + take]
                .copy_from_slice(&buf[pos..pos + take]);
            self.write_partial_len += take;
            pos += take;

            // When buffer is full, flush it
            if self.write_partial_len >= self.write_buf.capacity() {
                Self::raw_write(self.handle, self.write_buf.sub(self.write_partial_len))?;
                self.write_partial_len = 0;
            }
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
            match r {
                Ok(_) if written == 0 => {
                    return Err("write returned 0 bytes".to_string());
                }
                Ok(_) => { offset += written as usize; }
                Err(e) => {
                    return Err(e.to_string());
                }
            }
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

    /// Seek relative to the current position (for conv=sparse: skip NUL blocks).
    /// Equivalent to lseek(fd, size, SEEK_CUR).
    #[allow(dead_code)]
    pub fn seek_relative(&mut self, delta: i64) -> Result<(), String> {
        self.read_buf_pos = 0;
        self.read_buf_len = 0;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetFilePointerEx(
                self.handle, delta, None,
                windows::Win32::Storage::FileSystem::FILE_CURRENT,
            )
        };
        if r.is_err() { Err(format!("Relative seek by {} failed", delta)) } else { Ok(()) }
    }

    /// Get the current file offset.
    #[allow(dead_code)]
    pub fn position(&self) -> Result<u64, String> {
        let mut pos: i64 = 0;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetFilePointerEx(
                self.handle, 0, Some(&mut pos),
                windows::Win32::Storage::FileSystem::FILE_CURRENT,
            )
        };
        if r.is_err() { Err("Failed to get file position".to_string()) } else { Ok(pos as u64) }
    }

    pub fn flush(&mut self) -> Result<(), String> {
        // Flush write-coalescing buffer: write any pending data
        if self.write_partial_len > 0 {
            if self.is_raw_device {
                // With NO_BUFFERING, write size must be sector-aligned.
                // Round up to next sector boundary. Remaining bytes are
                // already zero-initialized by AlignedBuffer.
                let aligned = ((self.write_partial_len + SECTOR_SIZE - 1) / SECTOR_SIZE) * SECTOR_SIZE;
                Self::raw_write(self.handle, self.write_buf.sub(aligned))?;
            } else {
                Self::raw_write(self.handle, self.write_buf.sub(self.write_partial_len))?;
            }
            self.write_partial_len = 0;
        }
        // For regular files, flush the OS cache to ensure data is on disk.
        // For raw devices with NO_BUFFERING, data is already on disk, but
        // FlushFileBuffers is harmless (and ensures metadata flush).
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
impl Seek for WindowsBlockDevice {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let (distance, method) = match pos {
            SeekFrom::Start(n) => (n as i64, windows::Win32::Storage::FileSystem::FILE_BEGIN),
            SeekFrom::Current(n) => (n, windows::Win32::Storage::FileSystem::FILE_CURRENT),
            SeekFrom::End(n) => (n, windows::Win32::Storage::FileSystem::FILE_END),
        };
        self.read_buf_pos = 0;
        self.read_buf_len = 0;
        let mut new_pos: i64 = 0;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetFilePointerEx(
                self.handle, distance, Some(&mut new_pos), method,
            )
        };
        if r.is_err() {
            Err(std::io::Error::new(std::io::ErrorKind::Other, format!("Seek failed")))
        } else {
            Ok(new_pos as u64)
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsBlockDevice {
    fn drop(&mut self) { unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.handle); } }
}
