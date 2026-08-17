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

/// Whether the format requires decompression before raw write
#[allow(dead_code)]
pub fn needs_decompression(format: &str) -> bool {
    matches!(format, "gz" | "xz" | "bz2" | "zip")
}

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

pub fn open_image_reader(
    path: &str,
    format: &str,
) -> Result<(Box<dyn Read + Send>, Option<std::path::PathBuf>), String> {
    match format {
        "gz" => {
            let file = File::open(path).map_err(|e| format!("Cannot open image file: {}", e))?;
            Ok((Box::new(std::io::BufReader::with_capacity(BUF_SIZE, flate2::read::GzDecoder::new(file))), None))
        }
        "zip" => {
            let temp_path = extract_zip_first_entry(path)?;
            let tf = open_file_sequential(temp_path.to_str().unwrap_or(""))?;
            Ok((Box::new(tf), Some(temp_path)))
        }
        "xz" | "bz2" => {
            let temp_path = decompress_via_shell(path, format)?;
            let tf = open_file_sequential(temp_path.to_str().unwrap_or(""))?;
            Ok((Box::new(tf), Some(temp_path)))
        }
        _ => {
            let file = open_file_sequential(path)?;
            Ok((Box::new(file), None))
        }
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
        ).map_err(|e| format!("Cannot open {}: {}", path, e))?;
        Ok(File::from_raw_handle(handle.0 as *mut std::ffi::c_void))
    }
}

#[cfg(not(windows))]
pub fn open_file_sequential(path: &str) -> Result<File, String> {
    File::open(path).map_err(|e| format!("Cannot open {}: {}", path, e))
}

// ===== Shell decompression =====

fn run_decompress_pipeline(cmd: &str, args: &[&str], output_path: &std::path::Path) -> Result<bool, String> {
    let mut child = match std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    let mut stdout = child.stdout.take().unwrap();
    let mut out = File::create(output_path).map_err(|e| format!("Temp file: {}", e))?;
    let ok = std::io::copy(&mut stdout, &mut out).is_ok()
        && child.wait().map(|s| s.success()).unwrap_or(false);
    if !ok { let _ = child.kill(); }
    Ok(ok)
}

fn decompress_via_shell(path: &str, ext: &str) -> Result<std::path::PathBuf, String> {
    let output_path = std::env::temp_dir().join(format!("windd_{}.img", std::process::id()));
    let (cmd, args): (&str, Vec<&str>) = match ext {
        "xz" => ("xz", vec!["-dc", path]),
        "bz2" => ("bzip2", vec!["-dc", path]),
        _ => return Err(format!("Unsupported: {}", ext)),
    };
    if run_decompress_pipeline(cmd, &args, &output_path)? {
        return Ok(output_path);
    }
    if ext == "xz" && run_decompress_pipeline("7z", &["e", "-y", "-so", path], &output_path)? {
        return Ok(output_path);
    }
    Err(format!("Cannot decompress .{}: install {} (or 7z for xz)", ext, cmd))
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
