// block_device.rs — Windows block device I/O via WriteFile/ReadFile
//
// For raw devices (\\.\PhysicalDriveN, \\.\E:) we use:
//   FILE_FLAG_NO_BUFFERING  — bypass cache manager (no read-modify-write)
//   FILE_FLAG_WRITE_THROUGH — write through to disk (no OS write-behind)
//   FILE_FLAG_OVERLAPPED    — async I/O for double-buffered write pipeline
//
// Double-buffered async write pipeline (raw devices only):
//   While buffer A is being written to the USB device, buffer B is being
//   filled from the input.  When B is full, we wait for A to complete,
//   then start writing B while filling A.  This keeps the USB bus busy
//   100% of the time instead of ~50% with synchronous I/O.
//
// These flags require all I/O to be sector-aligned:
//   1. Buffer address aligned to sector size (satisfied by AlignedBuffer)
//   2. Transfer size must be a multiple of sector size
//   3. File offset must be sector-aligned (tracked manually for overlapped)
//
// For regular files we use normal buffered I/O (no alignment, no overlapped).
//
// OpenMode::ReadOnly  — synchronous, for verify (no overlapped)
// OpenMode::WriteOnly — overlapped async, for raw device writes
// OpenMode::ReadWrite — overlapped async, for raw device writes + verify-after

use std::io::{Read, Write, Seek, SeekFrom};

/// Default sector size for legacy 512n devices. Used as fallback when
/// IOCTL_DISK_GET_DRIVE_GEOMETRY fails.
const DEFAULT_SECTOR_SIZE: usize = 512;
const BUF_SIZE: usize = 8 * 1024 * 1024; // 8MB per buffer (16MB total for double-buffer)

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
    // === Double-buffered async write pipeline (raw devices only) ===
    //
    // Two 8MB aligned buffers alternate between "being filled" and "being written".
    // The OS writes one buffer via async WriteFile while we fill the other.
    // This eliminates USB bus idle time between writes.
    //
    // write_buf_a / write_buf_b: the two alternating buffers
    // fill_buf_a: true = currently filling A, false = filling B
    // fill_len: bytes accumulated in the current fill buffer
    // io_pending: an async WriteFile is in flight (need GetOverlappedResult before reuse)
    // write_offset: device position for the next write (manual tracking for overlapped)
    // overlapped: OVERLAPPED struct for async WriteFile
    // io_event: completion event for async WriteFile
    // is_overlapped: true if handle opened with FILE_FLAG_OVERLAPPED
    write_buf_a: Option<AlignedBuffer>,
    write_buf_b: Option<AlignedBuffer>,
    fill_buf_a: bool,
    fill_len: usize,
    io_pending: bool,
    write_offset: u64,
    overlapped: windows::Win32::System::IO::OVERLAPPED,
    io_event: windows::Win32::Foundation::HANDLE,
    is_overlapped: bool,
    // === Read-ahead buffer (unchanged) ===
    read_buf: AlignedBuffer,
    read_buf_pos: usize,
    read_buf_len: usize,
}

#[cfg(windows)]
impl WindowsBlockDevice {
    /// Open a block device with the given mode.
    /// Uses FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH for direct I/O.
    /// For WriteOnly/ReadWrite: also adds FILE_FLAG_OVERLAPPED for async writes.
    pub fn open(device_path: &str, mode: OpenMode, _write_through: bool) -> Result<Self, String> {
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH,
            FILE_FLAG_OVERLAPPED,
        };

        let path_wide = crate::win32::to_wide(device_path);

        let access = match mode {
            OpenMode::ReadOnly => windows::Win32::Foundation::GENERIC_READ.0,
            OpenMode::WriteOnly => windows::Win32::Foundation::GENERIC_WRITE.0,
            OpenMode::ReadWrite => {
                windows::Win32::Foundation::GENERIC_READ.0 | windows::Win32::Foundation::GENERIC_WRITE.0
            }
        };

        // ReadOnly: synchronous (for verify). WriteOnly/ReadWrite: overlapped (async writes).
        let use_overlapped = mode != OpenMode::ReadOnly;
        let flags = if use_overlapped {
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OVERLAPPED
        } else {
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH
        };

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

            // Create completion event for async I/O
            let (io_event, is_overlapped) = if use_overlapped {
                let event = windows::Win32::System::Threading::CreateEventW(
                    None, true, false, windows::core::PCWSTR::null(),
                ).map_err(|e| e.to_string())?;
                (event, true)
            } else {
                (windows::Win32::Foundation::HANDLE::default(), false)
            };

            Ok(WindowsBlockDevice {
                handle,
                is_raw_device: true,
                sector_size,
                write_buf_a: Some(AlignedBuffer::new(BUF_SIZE)),
                write_buf_b: Some(AlignedBuffer::new(BUF_SIZE)),
                fill_buf_a: true,
                fill_len: 0,
                io_pending: false,
                write_offset: 0,
                overlapped: windows::Win32::System::IO::OVERLAPPED::default(),
                io_event,
                is_overlapped,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    /// Open a regular file (not a block device) for writing.
    /// Uses normal buffered I/O (no NO_BUFFERING, no overlapped).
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
            CREATE_NEW
        } else if nocreat {
            OPEN_EXISTING
        } else if notrunc {
            OPEN_ALWAYS
        } else {
            CREATE_ALWAYS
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
                write_buf_a: None,
                write_buf_b: None,
                fill_buf_a: true,
                fill_len: 0,
                io_pending: false,
                write_offset: 0,
                overlapped: windows::Win32::System::IO::OVERLAPPED::default(),
                io_event: windows::Win32::Foundation::HANDLE::default(),
                is_overlapped: false,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    /// Open a regular file for reading with sequential scan hint.
    /// Uses normal buffered I/O (OS cache is beneficial for reads).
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
                write_buf_a: None,
                write_buf_b: None,
                fill_buf_a: true,
                fill_len: 0,
                io_pending: false,
                write_offset: 0,
                overlapped: windows::Win32::System::IO::OVERLAPPED::default(),
                io_event: windows::Win32::Foundation::HANDLE::default(),
                is_overlapped: false,
                read_buf: AlignedBuffer::new(BUF_SIZE),
                read_buf_pos: 0,
                read_buf_len: 0,
            })
        }
    }

    // ===== Synchronous write path (regular files) =====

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
                Ok(_) if written == 0 => return Err("write returned 0 bytes".to_string()),
                Ok(_) => { offset += written as usize; }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }

    // ===== Async write path (raw devices with overlapped I/O) =====

    /// Wait for the pending async write to complete (GetOverlappedResult).
    fn wait_io(&mut self) -> Result<(), String> {
        if !self.io_pending {
            return Ok(());
        }
        let mut transferred = 0u32;
        let r = unsafe {
            windows::Win32::System::IO::GetOverlappedResult(
                self.handle,
                &self.overlapped as *const _,
                &mut transferred as *mut _,
                true, // bWait = true
            )
        };
        self.io_pending = false;
        if r.is_err() {
            return Err(r.unwrap_err().to_string());
        }
        Ok(())
    }

    /// Start an async WriteFile on the current fill buffer.
    /// If an async write is already in flight, waits for it first.
    /// After starting, switches to the other buffer for filling.
    fn start_async_write(&mut self) -> Result<(), String> {
        // Wait for previous async write to complete before reusing overlapped
        if self.io_pending {
            self.wait_io()?;
        }

        let len = self.fill_len;
        let ss = self.sector_size;
        let aligned = ((len + ss - 1) / ss) * ss;

        // Pad tail to sector boundary with zeros
        if aligned > len {
            let pad_buf = if self.fill_buf_a { self.write_buf_a.as_mut().unwrap() } else { self.write_buf_b.as_mut().unwrap() };
            for b in &mut pad_buf.buf()[len..aligned] {
                *b = 0;
            }
        }

        // Get buffer data pointer via as_ptr to avoid aliasing issues
        // (buf() returns &mut which creates a temporary borrow; as_ptr is &self)
        let buf_ptr = if self.fill_buf_a {
            self.write_buf_a.as_ref().unwrap().as_ptr()
        } else {
            self.write_buf_b.as_ref().unwrap().as_ptr()
        };

        // Set write offset in OVERLAPPED
        let offset = self.write_offset;
        self.overlapped.Anonymous.Anonymous.Offset = (offset & 0xFFFFFFFF) as u32;
        self.overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        self.overlapped.hEvent = self.io_event;

        // Start async WriteFile
        let buf_slice = unsafe { std::slice::from_raw_parts(buf_ptr, aligned) };
        let r = unsafe {
            windows::Win32::Storage::FileSystem::WriteFile(
                self.handle,
                Some(buf_slice),
                None,
                Some(&mut self.overlapped as *mut _),
            )
        };

        match r {
            Ok(()) => {
                // Completed immediately (rare with NO_BUFFERING)
                self.write_offset += aligned as u64;
                self.io_pending = false;
            }
            Err(e) => {
                let pending = windows::Win32::Foundation::ERROR_IO_PENDING.to_hresult();
                if e.code() == pending {
                    // Async write in progress — will complete via GetOverlappedResult
                    self.write_offset += aligned as u64;
                    self.io_pending = true;
                } else {
                    return Err(e.to_string());
                }
            }
        }

        // Switch to the other buffer for filling
        self.fill_buf_a = !self.fill_buf_a;
        self.fill_len = 0;

        Ok(())
    }

    // ===== Public write API =====

    pub fn write_all(&mut self, buf: &[u8]) -> Result<(), String> {
        // Regular files: synchronous write, no alignment needed
        if !self.is_raw_device {
            return Self::raw_write(self.handle, buf);
        }

        // Raw devices: double-buffered async write pipeline
        let mut pos = 0;
        while pos < buf.len() {
            let cap = if self.fill_buf_a {
                self.write_buf_a.as_ref().unwrap().capacity()
            } else {
                self.write_buf_b.as_ref().unwrap().capacity()
            };
            let space = cap - self.fill_len;
            let take = std::cmp::min(space, buf.len() - pos);

            let fill_buf = if self.fill_buf_a { self.write_buf_a.as_mut().unwrap() } else { self.write_buf_b.as_mut().unwrap() };
            fill_buf.buf()[self.fill_len..self.fill_len + take]
                .copy_from_slice(&buf[pos..pos + take]);
            self.fill_len += take;
            pos += take;

            // When fill buffer is full, start async write and switch buffers
            if self.fill_len >= cap {
                self.start_async_write()?;
            }
        }
        Ok(())
    }

    /// Read up to `buf.len()` bytes (POSIX-style partial read).
    /// Returns the actual number of bytes read (0 at EOF).
    pub fn read_partial(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if self.read_buf_pos < self.read_buf_len {
            let avail = self.read_buf_len - self.read_buf_pos;
            let to_copy = std::cmp::min(avail, buf.len());
            buf[..to_copy].copy_from_slice(
                &self.read_buf.buf()[self.read_buf_pos..self.read_buf_pos + to_copy]
            );
            self.read_buf_pos += to_copy;
            return Ok(to_copy);
        }

        let read_cap = self.read_buf.capacity();
        let mut n = 0u32;
        let r = unsafe {
            windows::Win32::Storage::FileSystem::ReadFile(
                self.handle, Some(&mut self.read_buf.buf()[..read_cap]), Some(&mut n), None,
            )
        };
        if r.is_err() || n == 0 {
            return Ok(0);
        }
        self.read_buf_pos = 0;
        self.read_buf_len = n as usize;

        let to_copy = std::cmp::min(self.read_buf_len, buf.len());
        buf[..to_copy].copy_from_slice(&self.read_buf.buf()[..to_copy]);
        self.read_buf_pos = to_copy;
        Ok(to_copy)
    }

    /// Read exactly `buf.len()` bytes or fail. Used by verify_output.
    #[allow(dead_code)]
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut filled = 0;
        while filled < buf.len() {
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
        if self.is_overlapped {
            self.write_offset = pos;
        } else {
            let r = unsafe {
                windows::Win32::Storage::FileSystem::SetFilePointerEx(
                    self.handle, pos as i64, None,
                    windows::Win32::Storage::FileSystem::FILE_BEGIN,
                )
            };
            if r.is_err() { return Err(format!("Seek to {} failed", pos)); }
        }
        Ok(())
    }

    /// Seek relative to the current position (for conv=sparse: skip NUL blocks).
    pub fn seek_relative(&mut self, delta: i64) -> Result<(), String> {
        self.flush_write_pending()?;
        self.read_buf_pos = 0;
        self.read_buf_len = 0;
        if self.is_overlapped {
            self.write_offset = (self.write_offset as i64 + delta) as u64;
        } else {
            let r = unsafe {
                windows::Win32::Storage::FileSystem::SetFilePointerEx(
                    self.handle, delta, None,
                    windows::Win32::Storage::FileSystem::FILE_CURRENT,
                )
            };
            if r.is_err() { return Err(format!("Relative seek by {} failed", delta)); }
        }
        Ok(())
    }

    /// Get the current file offset.
    #[allow(dead_code)]
    pub fn position(&self) -> Result<u64, String> {
        if self.is_overlapped {
            Ok(self.write_offset)
        } else {
            let mut pos: i64 = 0;
            let r = unsafe {
                windows::Win32::Storage::FileSystem::SetFilePointerEx(
                    self.handle, 0, Some(&mut pos),
                    windows::Win32::Storage::FileSystem::FILE_CURRENT,
                )
            };
            if r.is_err() { Err("Failed to get file position".to_string()) } else { Ok(pos as u64) }
        }
    }

    /// Returns true if this is a raw device (NO_BUFFERING active).
    pub fn is_raw_device(&self) -> bool {
        self.is_raw_device
    }

    /// Flush pending write-buffer data to the device/file.
    /// For async (overlapped) devices: writes remaining data, waits for all I/O.
    /// Called internally before seek/read operations.
    fn flush_write_pending(&mut self) -> Result<(), String> {
        if self.fill_len > 0 {
            if self.is_raw_device && self.is_overlapped {
                // Async path: start async write (which waits for previous, then writes)
                self.start_async_write()?;
                // Wait for this final write to complete
                self.wait_io()?;
            } else if self.is_raw_device {
                // Sync raw device path: pad to sector and write
                let ss = self.sector_size;
                let aligned = ((self.fill_len + ss - 1) / ss) * ss;
                if aligned > self.fill_len {
                    let buf = if self.fill_buf_a { self.write_buf_a.as_mut().unwrap() } else { self.write_buf_b.as_mut().unwrap() };
                    for b in &mut buf.buf()[self.fill_len..aligned] { *b = 0; }
                }
                let buf = if self.fill_buf_a { self.write_buf_a.as_ref().unwrap().sub(aligned) } else { self.write_buf_b.as_ref().unwrap().sub(aligned) };
                Self::raw_write(self.handle, buf)?;
            } else {
                // Regular file: write_buf_a/b are None — this path is unreachable
                // because write_all() for regular files calls raw_write directly
                // without filling the buffer. Guard with unreachable for safety.
                unreachable!("flush_write_pending called for regular file with fill_len > 0");
            }
            self.fill_len = 0;
        }

        // Wait for any pending async write
        if self.io_pending {
            self.wait_io()?;
        }

        Ok(())
    }

    /// Set the file size to `size` bytes (for conv=sparse on regular files).
    pub fn set_file_size(&mut self, size: u64) -> Result<(), String> {
        self.flush_write_pending()?;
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
        unsafe {
            let _ = windows::Win32::Storage::FileSystem::FlushFileBuffers(self.handle);
        }
        Ok(())
    }
}

/// Query physical sector size via IOCTL_DISK_GET_DRIVE_GEOMETRY.
#[cfg(windows)]
fn query_sector_size(handle: windows::Win32::Foundation::HANDLE) -> Option<usize> {
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::IOCTL_DISK_GET_DRIVE_GEOMETRY;

    #[repr(C)]
    #[derive(Default)]
    struct DiskGeometry {
        cylinders: i64,
        media_type: u32,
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

// ===== Trait implementations =====

#[cfg(windows)]
impl Read for WindowsBlockDevice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.flush_write_pending()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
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
        if self.is_overlapped {
            // SeekFrom::Start is absolute, Current/End are relative
            self.write_offset = match pos {
                SeekFrom::Start(n) => n,
                SeekFrom::Current(_) => (self.write_offset as i64 + distance) as u64,
                SeekFrom::End(_) => {
                    // Seek from end: query file size, add distance.
                    // For raw devices, GetFileSizeEx may fail; fall back to 0.
                    let mut file_size: i64 = 0;
                    let r = unsafe {
                        windows::Win32::Storage::FileSystem::GetFileSizeEx(
                            self.handle, &mut file_size as *mut _,
                        )
                    };
                    if r.is_err() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Other, "Seek from end failed"));
                    }
                    (file_size + distance) as u64
                }
            };
            Ok(self.write_offset)
        } else {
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
}

#[cfg(windows)]
impl Drop for WindowsBlockDevice {
    fn drop(&mut self) {
        // Best-effort flush before closing handle
        let _ = self.flush_write_pending();
        if self.is_overlapped && !self.io_event.is_invalid() {
            unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.io_event); }
        }
        unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.handle); }
    }
}
