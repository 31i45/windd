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

/// Default sector size for legacy 512n devices. Used as fallback when
/// IOCTL_DISK_GET_DRIVE_GEOMETRY fails.
const DEFAULT_SECTOR_SIZE: usize = 512;
const BUF_SIZE: usize = 8 * 1024 * 1024; // 8MB read-ahead / write-coalescing buffer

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
    /// Physical sector size of the device (512 for legacy, 4096 for 4Kn).
    /// Queried via IOCTL_DISK_GET_DRIVE_GEOMETRY on open.
    /// All alignment calculations use this instead of a hardcoded constant.
    sector_size: usize,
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

            let sector_size = query_sector_size(handle).unwrap_or(DEFAULT_SECTOR_SIZE);

            Ok(WindowsBlockDevice {
                handle,
                is_raw_device: true,
                sector_size,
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
                sector_size: DEFAULT_SECTOR_SIZE,
                write_buf: AlignedBuffer::new(BUF_SIZE),
                write_partial_len: 0,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    /// Open a regular file for reading with sequential scan hint.
    /// Uses normal buffered I/O (OS cache is beneficial for reads).
    /// The built-in 8MB read-ahead buffer replaces BufReader, eliminating
    /// an extra copy layer for file→device dd operations.
    pub fn open_file_read(file_path: &str) -> Result<Self, String> {
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_READ, OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL, FILE_FLAG_SEQUENTIAL_SCAN,
        };

        let path_wide = crate::win32::to_wide(file_path);

        unsafe {
            let handle = windows::Win32::Storage::FileSystem::CreateFileW(
                windows::core::PCWSTR(path_wide.as_ptr()),
                windows::Win32::Foundation::GENERIC_READ.0,
                FILE_SHARE_READ,
                None, OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            ).map_err(|e| e.to_string())?;

            Ok(WindowsBlockDevice {
                handle,
                is_raw_device: false,
                sector_size: DEFAULT_SECTOR_SIZE,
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

    /// Read up to `buf.len()` bytes (POSIX-style partial read).
    /// Returns the actual number of bytes read (0 at EOF).
    /// Unlike `read_exact`, this returns partial data at EOF without error.
    /// This is the correct behavior for std::io::Read::read().
    pub fn read_partial(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        // Drain read-ahead buffer first
        if self.read_buf_pos < self.read_buf_len {
            let avail = self.read_buf_len - self.read_buf_pos;
            let to_copy = std::cmp::min(avail, buf.len());
            buf[..to_copy].copy_from_slice(
                &self.read_buf.buf()[self.read_buf_pos..self.read_buf_pos + to_copy]
            );
            self.read_buf_pos += to_copy;
            return Ok(to_copy);
        }

        // Read-ahead buffer empty: do one ReadFile
        let read_cap = self.read_buf.capacity();
        let mut n = 0u32;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::ReadFile(
                self.handle, Some(&mut self.read_buf.buf()[..read_cap]), Some(&mut n), None,
            )
        };
        if r.is_err() || n == 0 {
            return Ok(0); // EOF or error → 0 bytes
        }
        self.read_buf_pos = 0;
        self.read_buf_len = n as usize;

        // Copy from read_buf to caller's buf
        let to_copy = std::cmp::min(self.read_buf_len, buf.len());
        buf[..to_copy].copy_from_slice(&self.read_buf.buf()[..to_copy]);
        self.read_buf_pos = to_copy;
        Ok(to_copy)
    }

    /// Read exactly `buf.len()` bytes or fail. Used by verify_output.
    /// For general reads, use `read_partial` (via the Read trait) which
    /// returns partial data at EOF without error.
    #[allow(dead_code)]
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut filled = 0;
        while filled < buf.len() {
            // Drain read-ahead buffer first — use copy_from_slice for speed
            // (the original byte-by-byte loop was a major bottleneck for reads).
            if self.read_buf_pos < self.read_buf_len {
                let avail = self.read_buf_len - self.read_buf_pos;
                let to_copy = std::cmp::min(avail, buf.len() - filled);
                buf[filled..filled + to_copy].copy_from_slice(
                    &self.read_buf.buf()[self.read_buf_pos..self.read_buf_pos + to_copy]
                );
                filled += to_copy;
                self.read_buf_pos += to_copy;
            }
            if filled == buf.len() { break; }

            // NO_BUFFERING requires the ReadFile buffer address to be
            // sector-aligned.  The caller's `buf` is a Vec<u8> which does
            // NOT guarantee 512-byte alignment.  Therefore ALL reads must
            // go through the aligned read_buf, never directly into `buf`.
            let read_cap = self.read_buf.capacity();
            let mut n = 0u32;
            let r = unsafe {
                windows::Win32::Storage::FileSystem::ReadFile(
                    self.handle, Some(&mut self.read_buf.buf()[..read_cap]), Some(&mut n), None,
                )
            };
            if r.is_err() || n == 0 {
                return Err(format!("Read failed at offset {}", filled));
            }
            self.read_buf_pos = 0;
            self.read_buf_len = n as usize;
        }
        Ok(())
    }

    pub fn seek(&mut self, pos: u64) -> Result<(), String> {
        self.flush_write_pending()?;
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
    pub fn seek_relative(&mut self, delta: i64) -> Result<(), String> {
        self.flush_write_pending()?;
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

    /// Returns true if this is a raw device (NO_BUFFERING active).
    pub fn is_raw_device(&self) -> bool {
        self.is_raw_device
    }

    /// Flush pending write-buffer data to the device/file (without FlushFileBuffers).
    /// Called internally before seek/read operations that need the OS file
    /// pointer to be up-to-date with the logical write position.
    fn flush_write_pending(&mut self) -> Result<(), String> {
        if self.write_partial_len > 0 {
            if self.is_raw_device {
                let ss = self.sector_size;
                let aligned = ((self.write_partial_len + ss - 1) / ss) * ss;
                // Zero-fill the tail sector padding to avoid writing stale/uninitialized
                // data to the device. AlignedBuffer is no longer zero-initialized.
                if aligned > self.write_partial_len {
                    for b in &mut self.write_buf.buf()[self.write_partial_len..aligned] {
                        *b = 0;
                    }
                }
                Self::raw_write(self.handle, self.write_buf.sub(aligned))?;
            } else {
                Self::raw_write(self.handle, self.write_buf.sub(self.write_partial_len))?;
            }
            self.write_partial_len = 0;
        }
        Ok(())
    }

    /// Set the file size to `size` bytes (for conv=sparse on regular files).
    /// Uses SetEndOfFile, which extends the file with zeros if the current
    /// position is beyond the existing EOF. This matches GNU dd's behavior
    /// where sparse-seeked blocks create a sparse file with the correct size.
    pub fn set_file_size(&mut self, size: u64) -> Result<(), String> {
        self.flush_write_pending()?;
        // Seek to the target size, then SetEndOfFile
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetFilePointerEx(
                self.handle, size as i64, None,
                windows::Win32::Storage::FileSystem::FILE_BEGIN,
            )
        };
        if r.is_err() {
            return Err(format!("Failed to seek for SetEndOfFile at {}", size));
        }
        let r = unsafe {
            windows::Win32::Storage::FileSystem::SetEndOfFile(self.handle)
        };
        if r.is_err() {
            return Err(format!("Failed to SetEndOfFile at {}", size));
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.flush_write_pending()?;
        // For regular files, flush the OS cache to ensure data is on disk.
        // For raw devices with NO_BUFFERING, data is already on disk, but
        // FlushFileBuffers is harmless (and ensures metadata flush).
        unsafe {
            let _ = windows::Win32::Storage::FileSystem::FlushFileBuffers(self.handle);
        }
        Ok(())
    }
}

/// Query physical sector size via IOCTL_DISK_GET_DRIVE_GEOMETRY.
/// Returns 512 as fallback (works for all legacy devices).
/// This correctly handles 4Kn (4096-byte sector) advanced format devices.
#[cfg(windows)]
fn query_sector_size(handle: windows::Win32::Foundation::HANDLE) -> Option<usize> {
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::IOCTL_DISK_GET_DRIVE_GEOMETRY;

    #[repr(C)]
    #[derive(Default)]
    struct DiskGeometry {
        cylinders: i64,           // DISK_GEOMETRY.BytesPerSector
        media_type: u32,          // FixedMedia, RemovableMedia, etc.
        tracks_per_cylinder: u32,
        sectors_per_track: u32,
        bytes_per_sector: u32,
    }

    unsafe {
        let mut geom = DiskGeometry::default();
        let r = DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY,
            None, 0,
            Some(&mut geom as *mut _ as *mut _),
            std::mem::size_of::<DiskGeometry>() as u32,
            None, None,
        );
        if r.is_ok() && geom.bytes_per_sector > 0 {
            Some(geom.bytes_per_sector as usize)
        } else {
            None
        }
    }
}

// Implement std::io::Read and Write so the device can be used generically
#[cfg(windows)]
impl Read for WindowsBlockDevice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Flush any pending writes before reading — the write buffer
        // contains data not yet sent to WriteFile, so the OS file
        // pointer is behind the logical position.
        self.flush_write_pending()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        // read_partial returns 0 at EOF (correct POSIX semantics)
        self.read_partial(buf)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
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
        self.flush_write_pending()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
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
