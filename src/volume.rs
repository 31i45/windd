// volume.rs — Windows volume lock/dismount + disk properties refresh
//
// Required Windows sequence for raw disk writes:
//   1. Lock + Dismount ALL volumes on target disk
//   2. Open \\.\PhysicalDriveN and write raw data
//   3. Close handles (unlocks volumes) + IOCTL_DISK_UPDATE_PROPERTIES
//
// Dismount is required: without it, writing the first block to the physical
// drive overwrites the partition table, and Windows detects the corruption
// and auto-removes the volume, causing subsequent WriteFile calls to fail
// with ERROR_ACCESS_DENIED (0x80070005).  With lock+dismount, the volume
// is taken offline cleanly and all blocks can be written.

#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;

// ===== Device path resolution =====
//
// dd users may pass any of the following as of=:
//   \\.\PhysicalDrive3       — Win32 physical disk (preferred)
//   \\?\Device\Harddisk3\Partition0 — NT native path (chrysocome dd style)
//   E:                        — drive letter only
//   \\.\E:                    — Win32 volume device
//
// For writing an entire disk image, we normalize everything to
// \\.\PhysicalDriveN and return the disk index for volume scanning.

/// Resolve a user-provided device path to `\\.\PhysicalDriveN`.
/// Returns (canonical_path, disk_index, is_physical_disk).
/// If the path is a volume (e.g. `\\.\E:`), returns it as-is with is_physical_disk=false.
#[cfg(windows)]
pub fn resolve_device_path(user_path: &str) -> Result<(String, Option<u32>, bool), String> {
    // Case 1: Already a PhysicalDrive path
    if let Some(suffix) = user_path.strip_prefix(r"\\.\PhysicalDrive") {
        let idx: u32 = suffix.parse().map_err(|_| format!("Invalid drive number: {}", suffix))?;
        return Ok((format!(r"\\.\PhysicalDrive{}", idx), Some(idx), true));
    }

    // Case 2: NT native path \\?\Device\HarddiskN\PartitionM
    if user_path.starts_with(r"\\?\Device\Harddisk") {
        // Extract disk number from "HarddiskN"
        let after_harddisk = &user_path[r"\\?\Device\Harddisk".len()..];
        let disk_num_str: String = after_harddisk.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let idx: u32 = disk_num_str.parse().map_err(|_| format!("Cannot parse disk number from {}", user_path))?;
        // Partition0 = whole disk; other partitions are volume-level
        let is_whole_disk = after_harddisk.contains("Partition0");
        if is_whole_disk {
            return Ok((format!(r"\\.\PhysicalDrive{}", idx), Some(idx), true));
        }
        // For a specific partition, use the NT path directly
        return Ok((user_path.to_string(), None, false));
    }

    // Case 3: Drive letter only (e.g. "E:" or "E:\")
    let trimmed = user_path.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.ends_with(':') && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        let letter = trimmed.to_string();
        // Query which physical disk this volume belongs to
        match query_volume_disk_index(&format!(r"\\.\{}", letter)) {
            Ok(idx) => return Ok((format!(r"\\.\PhysicalDrive{}", idx), Some(idx), true)),
            Err(_) => {
                // Can't determine disk — treat as volume write
                return Ok((format!(r"\\.\{}", letter), None, false));
            }
        }
    }

    // Case 4: \\.\E: volume device
    if user_path.starts_with(r"\\.\") && user_path.len() == 6 && user_path.ends_with(':') {
        let _letter = &user_path[4..6];
        match query_volume_disk_index(user_path) {
            Ok(idx) => return Ok((format!(r"\\.\PhysicalDrive{}", idx), Some(idx), true)),
            Err(_) => return Ok((user_path.to_string(), None, false)),
        }
    }

    // Case 5: Regular file path (not a device) — just return as-is
    Ok((user_path.to_string(), None, false))
}

#[cfg(not(windows))]
pub fn resolve_device_path(user_path: &str) -> Result<(String, Option<u32>, bool), String> {
    Ok((user_path.to_string(), None, false))
}

/// Check if a path looks like a Windows device (not a regular file).
#[cfg(windows)]
pub fn is_device_path(path: &str) -> bool {
    path.starts_with(r"\\.\PhysicalDrive")
        || path.starts_with(r"\\?\Device\")
        || path.starts_with(r"\\.\")
        || (path.len() == 2 && path.ends_with(':'))
        || (path.len() == 3 && path.ends_with(":\\"))
}

#[cfg(not(windows))]
pub fn is_device_path(path: &str) -> bool {
    path.starts_with("/dev/")
}

// ===== Prepare volume: lock + dismount a single volume (e.g. \\\\.\E:) =====

/// Lock and dismount a single volume for writing.
/// Used when writing to a volume device path (e.g. `\\.\E:`) that
/// couldn't be resolved to a PhysicalDrive path.
/// Returns a Vec with a single VolumeLockGuard.
#[cfg(windows)]
pub fn prepare_volume_for_write(volume_path: &str) -> Result<Vec<VolumeLockGuard>, String> {
    let g = VolumeLockGuard::lock_and_dismount(volume_path).map_err(|e| {
        format!("Cannot lock {}: {}. Close all programs accessing the drive and retry.", volume_path, e)
    })?;
    Ok(vec![g])
}

#[cfg(not(windows))]
pub fn prepare_volume_for_write(_: &str) -> Result<Vec<()>, String> { Ok(Vec::new()) }

// ===== Prepare disk: brute-force enumerate all volumes on target disk =====

#[cfg(windows)]
pub fn prepare_disk_for_write(
    physical_drive: &str,
    known_mountpoints: &[String],
) -> Result<Vec<VolumeLockGuard>, String> {
    let disk_index: u32 = physical_drive
        .trim_start_matches(r"\\.\PhysicalDrive")
        .parse().unwrap_or(u32::MAX);

    let mut volume_paths = std::collections::HashSet::new();
    for mp in known_mountpoints { volume_paths.insert(mp.clone()); }

    // Brute-force scan C:-Z: to find ALL volumes on this disk
    for letter in b'C'..=b'Z' {
        let dl = format!("{}:", letter as char);
        if let Ok(disk) = query_volume_disk_index(&format!("\\\\.\\{}", dl)) {
            if disk == disk_index { volume_paths.insert(dl); }
        }
    }

    if volume_paths.is_empty() {
        return Ok(Vec::new());
    }

    let mut guards = Vec::new();
    for vol in &volume_paths {
        match VolumeLockGuard::lock_and_dismount(&format!("\\\\.\\{}", vol)) {
            Ok(g) => { guards.push(g); }
            Err(e) => {
                drop(guards);
                return Err(format!(
                    "Cannot lock {}: {}. Close all programs accessing the drive and retry.", vol, e));
            }
        }
    }
    Ok(guards)
}

#[cfg(not(windows))]
pub fn prepare_disk_for_write(_: &str, _: &[String]) -> Result<Vec<()>, String> { Ok(Vec::new()) }

// ===== Disk properties refresh =====

#[cfg(windows)]
pub fn refresh_disk_properties(physical_drive: &str) {
    use windows::Win32::Storage::FileSystem::{
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    use windows::Win32::System::Ioctl::IOCTL_DISK_UPDATE_PROPERTIES;
    let path_wide = crate::win32::to_wide(physical_drive);

    unsafe {
        let handle = windows::Win32::Storage::FileSystem::CreateFileW(
            windows::core::PCWSTR(path_wide.as_ptr()),
            windows::Win32::Foundation::GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None,
        );
        if let Ok(handle) = handle {
            let _ = DeviceIoControl(
                handle, IOCTL_DISK_UPDATE_PROPERTIES,
                None, 0, None, 0, None, None,
            );
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
pub fn refresh_disk_properties(_: &str) {}

// ===== Volume ↔ disk index query =====

#[cfg(windows)]
fn query_volume_disk_index(volume_path: &str) -> Result<u32, String> {
    use windows::Win32::Storage::FileSystem::{
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    use windows::Win32::Storage::FileSystem::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS;
    let path_wide = crate::win32::to_wide(volume_path);

    unsafe {
        let handle = windows::Win32::Storage::FileSystem::CreateFileW(
            windows::core::PCWSTR(path_wide.as_ptr()),
            windows::Win32::Foundation::GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None,
        ).map_err(|_| format!("Cannot open {}", volume_path))?;

        #[repr(C)] #[derive(Default)]
        struct DiskExtent { disk_number: u32, starting_offset: i64, extent_length: i64 }
        #[repr(C)]
        struct VolDiskExtents { number_of_extents: u32, extent: [DiskExtent; 1] }

        let mut exts = VolDiskExtents { number_of_extents: 0, extent: [DiskExtent::default()] };

        let result = DeviceIoControl(
            handle, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            None, 0,
            Some(&mut exts as *mut _ as *mut _), std::mem::size_of::<VolDiskExtents>() as u32,
            None, None,
        );
        let _ = windows::Win32::Foundation::CloseHandle(handle);

        if result.is_err() || exts.number_of_extents == 0 {
            return Err("DeviceIoControl failed".to_string());
        }
        Ok(exts.extent[0].disk_number)
    }
}

// ===== VolumeLockGuard: RAII lock + dismount =====

#[cfg(windows)]
pub struct VolumeLockGuard { handle: HANDLE }

#[cfg(windows)]
impl VolumeLockGuard {
    /// Lock and dismount a volume (FSCTL_LOCK_VOLUME + FSCTL_DISMOUNT_VOLUME).
    ///
    /// Dismount is required: without it, writing the first block to the
    /// physical drive overwrites the partition table, and Windows detects
    /// the corruption and auto-removes the volume, causing subsequent
    /// WriteFile calls to fail with ERROR_ACCESS_DENIED (0x80070005).
    /// With lock+dismount, the volume is taken offline cleanly and all
    /// blocks can be written to the physical drive.
    pub fn lock_and_dismount(volume_path: &str) -> Result<Self, String> {
        use std::thread;
        use std::time::Duration;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL,
        };
        use windows::Win32::System::IO::DeviceIoControl;
        use windows::Win32::System::Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME};

        let path_wide = crate::win32::to_wide(volume_path);

        unsafe {
            let handle = windows::Win32::Storage::FileSystem::CreateFileW(
                windows::core::PCWSTR(path_wide.as_ptr()),
                windows::Win32::Foundation::GENERIC_READ.0 | windows::Win32::Foundation::GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None,
            ).map_err(|e| format!("Cannot open {}: {}", volume_path, e))?;

            // Retry lock up to 5 times (matches BalenaEtcher)
            let mut locked = false;
            for attempt in 1..=5u32 {
                if DeviceIoControl(handle, FSCTL_LOCK_VOLUME, None, 0, None, 0, None, None).is_ok() {
                    locked = true;
                    break;
                }
                if attempt < 5 { thread::sleep(Duration::from_secs(1)); }
            }
            if !locked {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                return Err(format!("Cannot lock {} after 5 attempts", volume_path));
            }

            if DeviceIoControl(handle, FSCTL_DISMOUNT_VOLUME, None, 0, None, 0, None, None).is_err() {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                return Err(format!("Cannot dismount {}", volume_path));
            }

            Ok(VolumeLockGuard { handle })
        }
    }
}

#[cfg(windows)]
impl Drop for VolumeLockGuard {
    fn drop(&mut self) { unsafe { let _ = windows::Win32::Foundation::CloseHandle(self.handle); } }
}
