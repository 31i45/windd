// detect.rs — Image format detection, size estimation, reader construction
//
// Single source of truth for supported formats (OCP):
//   add a format here → detect + open both work automatically

use std::fs::File;
use std::io::Read;

const BUF_SIZE: usize = 8 * 1024 * 1024; // 8MB read buffer for decompression

// ===== Format info =====

#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub format: String,
}

// ===== Format registry (OCP: single place to add new formats) =====

fn file_ext(path: &str) -> String {
    std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "unknown".to_string())
}

// ===== Detection =====

pub fn detect_format(path: &str) -> ImageInfo {
    let ext = file_ext(path);

    let format = match ext.as_str() {
        "xz" | "bz2" => ext,
        "gz" => "gz".to_string(),
        "zip" => "zip".to_string(),
        _ => "raw".to_string(),
    };

    ImageInfo { format }
}

// ===== Image reader construction =====

pub fn open_image_reader(path: &str, format: &str) -> Result<Box<dyn Read + Send>, String> {
    match format {
        "gz" => {
            let file = File::open(path).map_err(|e| format!("Cannot open image file: {}", e))?;
            Ok(Box::new(std::io::BufReader::with_capacity(BUF_SIZE, flate2::read::GzDecoder::new(file))))
        }
        "zip" => {
            let temp_path = extract_zip_first_entry(path)?;
            let tf = open_file_sequential(temp_path.to_str().unwrap_or(""))?;
            Ok(Box::new(TempFileReader { file: Some(tf), path: temp_path }))
        }
        "xz" => {
            let file = File::open(path).map_err(|e| format!("Cannot open image file: {}", e))?;
            let decoder = xz2::read::XzDecoder::new(file);
            Ok(Box::new(std::io::BufReader::with_capacity(BUF_SIZE, decoder)))
        }
        "bz2" => {
            let file = File::open(path).map_err(|e| format!("Cannot open image file: {}", e))?;
            let decoder = bzip2::read::BzDecoder::new(file);
            Ok(Box::new(std::io::BufReader::with_capacity(BUF_SIZE, decoder)))
        }
        _ => {
            let file = open_file_sequential(path)?;
            Ok(Box::new(file))
        }
    }
}

/// Reader for a temporary extracted ZIP entry that deletes the temp file on drop.
///
/// On Windows a file cannot be deleted while a handle to it is open, so the
/// handle is held in an `Option` and released (`take`) before removal.
struct TempFileReader {
    file: Option<File>,
    path: std::path::PathBuf,
}

impl Read for TempFileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.as_mut().unwrap().read(buf)
    }
}

impl Drop for TempFileReader {
    fn drop(&mut self) {
        self.file.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

// ===== Sequential file open (Windows: FILE_FLAG_SEQUENTIAL_SCAN) =====

#[cfg(windows)]
pub fn open_file_sequential(path: &str) -> Result<File, String> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL, FILE_FLAG_SEQUENTIAL_SCAN,
    };
    let path_wide = crate::win32::to_wide(path);
    unsafe {
        let handle = CreateFileW(
            windows::core::PCWSTR(path_wide.as_ptr()),
            windows::Win32::Foundation::GENERIC_READ.0,
            FILE_SHARE_READ,
            None, OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        ).map_err(|e| e.to_string())?;
            Ok(File::from_raw_handle(handle.0 as *mut std::ffi::c_void))
    }
}

#[cfg(not(windows))]
pub fn open_file_sequential(path: &str) -> Result<File, String> {
    File::open(path).map_err(|e| e.to_string())
}

fn extract_zip_first_entry(zip_path: &str) -> Result<std::path::PathBuf, String> {
    let file = File::open(zip_path).map_err(|e| format!("Cannot open ZIP: {}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("ZIP error: {}", e))?;
    if archive.len() == 0 { return Err("ZIP is empty".to_string()); }
    let temp_path = std::env::temp_dir().join(format!("windd_{}.img", std::process::id()));
    let mut entry = archive.by_index(0).map_err(|e| format!("ZIP entry: {}", e))?;
    let mut out = File::create(&temp_path).map_err(|e| format!("Temp file: {}", e))?;
    std::io::copy(&mut entry, &mut out).map_err(|e| format!("ZIP extract: {}", e))?;
    Ok(temp_path)
}
