// drive.rs — Windows drive enumeration using WMI
// Outputs to CLI table format for `windd --list`
//
// PowerShell CIM query → TSV text → manual parse (no serde dependency)

use std::os::windows::process::CommandExt;
use std::process::Command;

use crate::error::DdError;

// CREATE_NO_WINDOW flag prevents PowerShell console from flashing
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone)]
pub struct Drive {
    pub raw: String,              // e.g. "\\.\PhysicalDrive0"
    pub description: String,     // e.g. "Generic Flash Disk USB Device"
    pub size: u64,                // bytes
    pub is_system: bool,          // system drive (has Windows installed)
    pub mountpoints: Vec<String>, // drive letters e.g. ["E:"]
}

pub fn list_drives() -> Result<Vec<Drive>, DdError> {
    // PowerShell outputs TSV: Index\tModel\tSize\tMountpoints\tIsSystem
    // Using \t as delimiter (models can contain spaces but not tabs)
    let script = r#"
    Get-CimInstance -ClassName Win32_DiskDrive | Sort-Object Index | ForEach-Object {
        $disk = $_
        $partitions = Get-CimInstance -Query "ASSOCIATORS OF {$($disk.Path)} WHERE ResultClass=Win32_DiskPartition"
        $mountpoints = @()
        $isSystem = $false
        foreach ($part in $partitions) {
            if ($part.BootPartition) { $isSystem = $true }
            $logicalDisks = Get-CimInstance -Query "ASSOCIATORS OF {$($part.Path)} WHERE ResultClass=Win32_LogicalDisk"
            foreach ($ld in $logicalDisks) {
                $mountpoints += $ld.DeviceID
                if ($ld.DeviceID) {
                    $winDir = "$($ld.DeviceID)\Windows"
                    if (Test-Path $winDir) { $isSystem = $true }
                }
            }
        }
        $model = $disk.Model
        if ($null -eq $model) { $model = "Unknown" }
        # Replace tabs in model just in case
        $model = $model -replace "`t", " "
        [string]$disk.Index + "`t" + $model + "`t" + [math]::Floor($disk.Size) + "`t" + ($mountpoints -join ";") + "`t" + $isSystem
    }
    "#;

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to run PowerShell: {}", e))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("PowerShell WMI query failed: {}", err.trim()).into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut result = Vec::new();

    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }

        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 5 { continue; }

        let index: u32 = match fields[0].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let model = fields[1].to_string();
        let size: u64 = match fields[2].parse() {
            Ok(v) => v,
            Err(_) => 0,
        };
        let mountpoints: Vec<String> = if fields[3].is_empty() {
            Vec::new()
        } else {
            fields[3].split(';').map(|s| s.to_string()).collect()
        };
        let is_system = fields[4].trim().eq_ignore_ascii_case("True");

        result.push(Drive {
            raw: format!(r"\\.\PhysicalDrive{}", index),
            description: model,
            size,
            is_system,
            mountpoints,
        });
    }

    Ok(result)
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
