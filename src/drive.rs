// drive.rs — Windows drive enumeration using native Win32 APIs
//
// Replaces the PowerShell WMI query with direct Win32 calls:
//   - Physical disks: iterate PhysicalDrive0..PhysicalDrive255, open each,
//     query geometry (size) and storage property (model).
//   - Mountpoints: iterate C:-Z: drive letters, query volume disk extents
//     to map each letter to its physical disk.
//   - System drive: check if \Windows exists on any mountpoint.
//
// No PowerShell subprocess, no WMI, no external dependency — pure Win32.

use std::collections::HashMap;

use crate::error::DdError;

#[derive(Debug, Clone)]
pub struct Drive {
    pub raw: String,              // e.g. "\\.\PhysicalDrive0"
    pub description: String,     // e.g. "Generic Flash Disk USB Device"
    pub size: u64,                // bytes
    pub is_system: bool,          // system drive (has Windows installed)
    pub mountpoints: Vec<String>, // drive letters e.g. ["E:"]
}

#[cfg(windows)]
pub fn list_drives() -> Result<Vec<Drive>, DdError> {
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL,
    };
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        IOCTL_DISK_GET_DRIVE_GEOMETRY,
        IOCTL_STORAGE_QUERY_PROPERTY,
        PropertyStandardQuery,
        StorageDeviceProperty,
    };
    use windows::core::PCWSTR;

    // ===== Phase 1: Enumerate physical disks =====
    //
    // We iterate PhysicalDrive0 through PhysicalDrive255. A CreateFileW
    // failure means the disk doesn't exist — we stop after the first
    // gap of 5 consecutive failures to avoid probing 255 devices.

    #[repr(C)]
    #[derive(Default)]
    struct DiskGeometry {
        cylinders: i64,
        media_type: u32,
        tracks_per_cylinder: u32,
        sectors_per_track: u32,
        bytes_per_sector: u32,
    }

    // STORAGE_PROPERTY_QUERY
    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional_parameters: [u8; 8],
    }

    // STORAGE_DEVICE_DESCRIPTOR (partial — we read the variable-length fields manually)
    #[repr(C)]
    #[derive(Default)]
    struct StorageDeviceDescriptor {
        version: u32,
        size: u32,
        device_type: u8,
        device_type_modifier: u8,
        removable_media: bool,
        command_queueing: bool,
        vendor_id_offset: u32,
        product_id_offset: u32,
        product_revision_offset: u32,
        serial_number_offset: u32,
        bus_type: u32,
        raw_properties_length: u32,
    }

    let mut drives: Vec<Drive> = Vec::new();
    let mut consecutive_failures = 0u32;

    for idx in 0u32..256 {
        if consecutive_failures >= 5 {
            break;
        }

        let path = format!(r"\\.\PhysicalDrive{}", idx);
        let path_wide = crate::win32::to_wide(&path);

        // Try opening with zero access first (works without admin for IOCTL queries).
        // If that fails, retry with GENERIC_READ (admin only).
        let handle_result = unsafe {
            CreateFileW(
                PCWSTR(path_wide.as_ptr()),
                0,  // zero access — just for IOCTL queries (works without admin)
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        let handle = if handle_result.is_err() {
            let handle2 = unsafe {
                CreateFileW(
                    PCWSTR(path_wide.as_ptr()),
                    windows::Win32::Foundation::GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            match handle2 {
                Ok(h) => h,
                Err(_) => { consecutive_failures += 1; continue; }
            }
        } else {
            handle_result.unwrap()
        };

        // Query geometry for size
        let mut geom = DiskGeometry::default();
        let geom_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_DRIVE_GEOMETRY,
                None, 0,
                Some(&mut geom as *mut _ as *mut _),
                std::mem::size_of::<DiskGeometry>() as u32,
                None, None,
            ).is_ok()
        };

        let size: u64 = if geom_ok && geom.bytes_per_sector > 0 {
            geom.cylinders as u64
                * geom.tracks_per_cylinder as u64
                * geom.sectors_per_track as u64
                * geom.bytes_per_sector as u64
        } else {
            0
        };

        // Query storage property for model (product ID)
        let mut model = String::new();
        let query = StoragePropertyQuery {
            property_id: StorageDeviceProperty.0 as u32,
            query_type: PropertyStandardQuery.0 as u32,
            additional_parameters: [0u8; 8],
        };

        // Buffer for storage descriptor (up to 8KB — enough for vendor+product strings)
        let mut buf = vec![0u8; 8192];
        let mut bytes_returned: u32 = 0;
        let storage_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some(&query as *const _ as *const _),
                std::mem::size_of::<StoragePropertyQuery>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut bytes_returned as *mut _),
                None,
            ).is_ok()
        };

        if storage_ok && bytes_returned >= std::mem::size_of::<StorageDeviceDescriptor>() as u32 {
            let desc: &StorageDeviceDescriptor = unsafe {
                &*(buf.as_ptr() as *const StorageDeviceDescriptor)
            };

            // Read product ID string from the descriptor's variable-length data area
            if desc.product_id_offset > 0 && (desc.product_id_offset as usize) < buf.len() {
                let start = desc.product_id_offset as usize;
                let end = buf[start..].iter().position(|&b| b == 0)
                    .map(|p| start + p)
                    .unwrap_or(buf.len());
                model = String::from_utf8_lossy(&buf[start..end])
                    .trim()
                    .to_string();
            }

            // If no product ID, try vendor ID
            if model.is_empty() && desc.vendor_id_offset > 0
                && (desc.vendor_id_offset as usize) < buf.len()
            {
                let start = desc.vendor_id_offset as usize;
                let end = buf[start..].iter().position(|&b| b == 0)
                    .map(|p| start + p)
                    .unwrap_or(buf.len());
                model = String::from_utf8_lossy(&buf[start..end])
                    .trim()
                    .to_string();
            }
        }

        if model.is_empty() {
            model = "Unknown".to_string();
        }

        let _ = unsafe { CloseHandle(handle) };

        drives.push(Drive {
            raw: path,
            description: model,
            size,
            is_system: false,
            mountpoints: Vec::new(),
        });
    }

    // ===== Phase 2: Map drive letters to physical disks =====
    //
    // Iterate C:-Z: and query IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS
    // to find which physical disk each letter belongs to.

    let mut disk_mountpoints: HashMap<u32, Vec<String>> = HashMap::new();
    let mut system_disk: Option<u32> = None;

    for letter in b'C'..=b'Z' {
        let dl = format!("{}:", letter as char);
        let vol_path = format!(r"\\.\{}", dl);
        let vol_wide = crate::win32::to_wide(&vol_path);

        // Open with zero access (works without admin for IOCTL queries).
        // If that fails, retry with GENERIC_READ.
        let handle_result = unsafe {
            CreateFileW(
                PCWSTR(vol_wide.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        };
        let handle = if handle_result.is_err() {
            match unsafe {
                CreateFileW(
                    PCWSTR(vol_wide.as_ptr()),
                    windows::Win32::Foundation::GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(h) => h,
                Err(_) => continue,
            }
        } else {
            handle_result.unwrap()
        };

        #[repr(C)]
        #[derive(Default)]
        struct DiskExtent {
            disk_number: u32,
            starting_offset: i64,
            extent_length: i64,
        }
        #[repr(C)]
        #[derive(Default)]
        struct VolDiskExtents {
            number_of_extents: u32,
            extent: [DiskExtent; 1],
        }

        let mut exts = VolDiskExtents::default();
        let ok = unsafe {
            use windows::Win32::Storage::FileSystem::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS;
            DeviceIoControl(
                handle,
                IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                None, 0,
                Some(&mut exts as *mut _ as *mut _),
                std::mem::size_of::<VolDiskExtents>() as u32,
                None, None,
            ).is_ok()
        };

        let _ = unsafe { CloseHandle(handle) };

        if ok && exts.number_of_extents > 0 {
            let disk_num = exts.extent[0].disk_number;
            disk_mountpoints
                .entry(disk_num)
                .or_default()
                .push(dl.clone());

            // Check if this is the system drive (has \Windows)
            let win_dir = format!(r"{}\Windows", dl);
            if std::path::Path::new(&win_dir).exists() {
                system_disk = Some(disk_num);
            }
        }
    }

    // ===== Phase 3: Merge mountpoints and system flag into drives =====

    for drive in &mut drives {
        // Extract disk index from raw path (\\.\PhysicalDriveN)
        if let Some(suffix) = drive.raw.strip_prefix(r"\\.\PhysicalDrive") {
            if let Ok(idx) = suffix.parse::<u32>() {
                if let Some(mps) = disk_mountpoints.get(&idx) {
                    drive.mountpoints = mps.clone();
                }
                if system_disk == Some(idx) {
                    drive.is_system = true;
                }
            }
        }
    }

    Ok(drives)
}

#[cfg(not(windows))]
pub fn list_drives() -> Result<Vec<Drive>, DdError> {
    Ok(Vec::new())
}

/// Format drive list as a human-readable table for `windd --list`.
pub fn format_drive_table(drives: &[Drive]) -> String {
    if drives.is_empty() {
        return "No drives found.".to_string();
    }

    // Calculate column widths
    let mut dev_w = 4;       // "Device"
    let mut desc_w = 5;      // "Model"
    let mut size_w = 4;      // "Size"
    let sys_w = 6;       // "System"
    let mut mnt_w = 11;      // "Mountpoints"

    for d in drives {
        dev_w = dev_w.max(d.raw.len());
        desc_w = desc_w.max(d.description.len());
        let size_str = format_size(d.size);
        size_w = size_w.max(size_str.len());
        let mnt = d.mountpoints.join(", ");
        mnt_w = mnt_w.max(mnt.len());
    }

    let line = format!(
        "+{}+{}+{}+{}+{}+",
        "-".repeat(dev_w + 2),
        "-".repeat(desc_w + 2),
        "-".repeat(size_w + 2),
        "-".repeat(sys_w + 2),
        "-".repeat(mnt_w + 2),
    );

    let mut out = String::new();
    out.push_str(&line);
    out.push('\n');
    out.push_str(&format!(
        "| {:<dev_w$} | {:<desc_w$} | {:<size_w$} | {:<sys_w$} | {:<mnt_w$} |\n",
        "Device", "Model", "Size", "System", "Mountpoints",
        dev_w = dev_w, desc_w = desc_w, size_w = size_w,
        sys_w = sys_w, mnt_w = mnt_w,
    ));
    out.push_str(&line);
    out.push('\n');

    for d in drives {
        let size_str = format_size(d.size);
        let sys_str = if d.is_system { "Yes" } else { "No" };
        let mnt_str = d.mountpoints.join(", ");
        out.push_str(&format!(
            "| {:<dev_w$} | {:<desc_w$} | {:<size_w$} | {:<sys_w$} | {:<mnt_w$} |\n",
            d.raw, d.description, size_str, sys_str, mnt_str,
            dev_w = dev_w, desc_w = desc_w, size_w = size_w,
            sys_w = sys_w, mnt_w = mnt_w,
        ));
    }
    out.push_str(&line);
    out
}

/// Format bytes into human-readable string (e.g. "32 GB", "1.0 TB").
fn format_size(bytes: u64) -> String {
    const UNITS: &[(&str, u64)] = &[
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("KB", 1_000),
    ];
    for &(unit, divisor) in UNITS {
        if bytes >= divisor {
            let val = bytes as f64 / divisor as f64;
            if val >= 100.0 {
                return format!("{:.0} {}", val, unit);
            } else if val >= 10.0 {
                return format!("{:.1} {}", val, unit);
            } else {
                return format!("{:.2} {}", val, unit);
            }
        }
    }
    format!("{} B", bytes)
}
