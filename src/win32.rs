// win32.rs — Shared Windows utilities: wide string conversion, aligned memory

#[cfg(windows)]
pub fn to_wide(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// ===== Aligned buffer for FILE_FLAG_NO_BUFFERING =====
//
// FILE_FLAG_NO_BUFFERING requires:
//   1. Buffer address aligned to disk sector size (512 bytes)
//   2. Write size is multiple of sector size
//   3. Write offset is sector-aligned (sequential writes satisfy this)
//
// Vec<u8> does NOT guarantee 512-byte alignment, so we use _aligned_malloc.

#[cfg(windows)]
pub struct AlignedBuffer {
    ptr: *mut u8,
    capacity: usize,
}

#[cfg(windows)]
impl AlignedBuffer {
    /// Allocate a buffer aligned to 512 bytes (sector alignment for NO_BUFFERING).
    /// Capacity is rounded up to sector boundary. Buffer is **not** zero-initialized
    /// for performance: write buffers are filled before use, read buffers are filled
    /// by ReadFile. The caller must ensure partial-flush tail sectors are zeroed
    /// (see `flush_write_pending` in block_device.rs).
    pub fn new(size: usize) -> Self {
        let capacity = ((size + 511) / 512) * 512;
        unsafe {
            let ptr = _aligned_malloc(capacity, 512) as *mut u8;
            if ptr.is_null() {
                panic!("AlignedBuffer: _aligned_malloc failed for {} bytes", capacity);
            }
            Self { ptr, capacity }
        }
    }

    /// Full capacity mutable slice — for read/write operations
    pub fn buf(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.capacity) }
    }

    /// Immutable slice of first `len` bytes
    pub fn sub(&self, len: usize) -> &[u8] {
        debug_assert!(len <= self.capacity);
        unsafe { std::slice::from_raw_parts(self.ptr, len) }
    }

    pub fn capacity(&self) -> usize { self.capacity }
}

#[cfg(windows)]
impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe { _aligned_free(self.ptr as *mut std::ffi::c_void); }
    }
}

// Extern _aligned_malloc / _aligned_free (MSVC runtime)
#[cfg(windows)]
extern "C" {
    fn _aligned_malloc(size: usize, alignment: usize) -> *mut std::ffi::c_void;
    fn _aligned_free(ptr: *mut std::ffi::c_void);
}
