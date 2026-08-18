// setup.rs — windd_setup: installer for windd
//
// What it does:
//   1. Checks for and requests UAC elevation (admin privileges)
//   2. Copies windd.exe (bundled alongside windd_setup.exe) to C:\Program Files\windd\
//   3. Creates dd.exe as a hard link to windd.exe (so invoking "dd" behaves like GNU dd)
//   4. Adds the install directory to the system PATH (HKLM\SYSTEM\...\Environment)
//   5. Supports --uninstall to reverse all of the above
//
// Usage:
//   windd_setup.exe              Install (or update) windd + dd alias
//   windd_setup.exe --uninstall Remove windd + dd alias + PATH entry
//   windd_setup.exe --help      Show help

#![cfg_attr(not(debug_assertions), windows_subsystem = "console")]

use std::path::{Path, PathBuf};

const INSTALL_DIR: &str = r"C:\Program Files\windd";
const ENV_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h" || a == "/?") {
        print_help();
        return;
    }

    if args.iter().any(|a| a == "--uninstall") {
        if !is_elevated() {
            re_elevate(&args);
            return;
        }
        match uninstall() {
            Ok(()) => println!("windd: uninstallation complete."),
            Err(e) => {
                eprintln!("windd: uninstall failed: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    // Install
    if !is_elevated() {
        re_elevate(&args);
        return;
    }

    match install() {
        Ok(()) => {
            println!("windd: installation complete.");
            println!("  Installed to: {}", INSTALL_DIR);
            println!("  Commands available: windd, dd");
            println!("  Open a NEW terminal window for PATH to take effect.");
        }
        Err(e) => {
            eprintln!("windd: installation failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn print_help() {
    println!("windd_setup {} — installer for windd\n", env!("CARGO_PKG_VERSION"));
    println!("Usage: windd_setup [OPTION]\n");
    println!("Options:");
    println!("  (none)       Install windd + dd alias to {}", INSTALL_DIR);
    println!("  --uninstall  Remove windd + dd alias + PATH entry");
    println!("  --help       Show this help");
}

// ===== Elevation check =====

#[cfg(windows)]
fn is_elevated() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token, TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut size,
        ).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
fn is_elevated() -> bool { true }

// ===== Re-elevate via ShellExecuteW "runas" =====

#[cfg(windows)]
fn re_elevate(args: &[String]) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("windd_setup.exe"));
    let exe_str = exe.to_string_lossy().to_string();

    // Build command-line args
    let params = args[1..].join(" ");

    let exe_wide = to_wide(&exe_str);
    let verb_wide = to_wide("runas");
    let params_wide = to_wide(&params);

    unsafe {
        let _ = ShellExecuteW(
            None,
            windows::core::PCWSTR(verb_wide.as_ptr()),
            windows::core::PCWSTR(exe_wide.as_ptr()),
            windows::core::PCWSTR(params_wide.as_ptr()),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
    std::process::exit(0);
}

#[cfg(not(windows))]
fn re_elevate(_args: &[String]) {}

// ===== Wide string conversion =====

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// ===== Install =====

// === Embedded windd.exe ===
//
// windd.exe is baked into windd_setup.exe at compile time via include_bytes!.
// This enables single-file distribution: the user downloads only windd_setup.exe
// and everything works — no separate windd.exe needed.
//
// build.rs copies target/release/windd.exe to its OUT_DIR/windd_embedded.exe,
// then passes that directory path via cargo:rustc-env=EMBEDDED_DIR.
// If windd.exe wasn't built yet (first build), the placeholder is empty (0 bytes)
// and we fall back to looking for windd.exe alongside the setup exe.

/// The embedded windd.exe binary (may be empty if not built yet).
#[cfg(windows)]
const EMBEDDED_WINDD: &[u8] = include_bytes!(concat!(
    env!("EMBEDDED_DIR"),
    "/windd_embedded.exe"
));

fn install() -> Result<(), String> {
    // 1. Create install directory
    let install_dir = Path::new(INSTALL_DIR);
    if !install_dir.exists() {
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("cannot create {}: {}", INSTALL_DIR, e))?;
    }

    // 2. Write windd.exe — prefer embedded bytes, fall back to file alongside
    let windd_dst = install_dir.join("windd.exe");
    let _ = std::fs::remove_file(&windd_dst); // Remove old file first

    #[cfg(windows)]
    {
        if !EMBEDDED_WINDD.is_empty() {
            std::fs::write(&windd_dst, EMBEDDED_WINDD)
                .map_err(|e| format!("cannot write windd.exe to {}: {}", INSTALL_DIR, e))?;
        } else {
            write_windd_from_file(&windd_dst)?;
        }
    }

    #[cfg(not(windows))]
    {
        write_windd_from_file(&windd_dst)?;
    }

    // 4. Create dd.exe as a hard link to windd.exe
    let dd_dst = install_dir.join("dd.exe");
    let _ = std::fs::remove_file(&dd_dst);
    create_hard_link(&windd_dst, &dd_dst)?;

    // 5. Add install dir to system PATH
    add_to_path(INSTALL_DIR)?;

    // 6. Broadcast WM_SETTINGCHANGE so other apps pick up the new PATH
    broadcast_setting_change();

    Ok(())
}

/// Fallback: find windd.exe alongside setup exe or in target/release,
/// then copy it to the install directory.
fn write_windd_from_file(windd_dst: &Path) -> Result<(), String> {
    let setup_exe = std::env::current_exe()
        .map_err(|e| format!("cannot find setup exe path: {}", e))?;
    let setup_dir = setup_exe.parent()
        .ok_or("cannot determine setup directory")?;

    let mut windd_src = setup_dir.join("windd.exe");
    if !windd_src.exists() {
        if let Some(workspace) = setup_dir.parent() {
            let dev_path = workspace.join("target").join("release").join("windd.exe");
            if dev_path.exists() {
                windd_src = dev_path;
            }
        }
    }
    if !windd_src.exists() {
        return Err(format!(
            "windd.exe not found alongside setup exe at {}",
            setup_dir.display()
        ));
    }
    std::fs::copy(&windd_src, windd_dst)
        .map_err(|e| format!("cannot copy windd.exe to {}: {}", windd_dst.display(), e))?;
    Ok(())
}

// ===== Uninstall =====

fn uninstall() -> Result<(), String> {
    let install_dir = Path::new(INSTALL_DIR);

    // 1. Remove dd.exe
    let dd_dst = install_dir.join("dd.exe");
    if dd_dst.exists() {
        std::fs::remove_file(&dd_dst)
            .map_err(|e| format!("cannot remove {}: {}", dd_dst.display(), e))?;
    }

    // 2. Remove windd.exe
    let windd_dst = install_dir.join("windd.exe");
    if windd_dst.exists() {
        std::fs::remove_file(&windd_dst)
            .map_err(|e| format!("cannot remove {}: {}", windd_dst.display(), e))?;
    }

    // 3. Remove install directory (if empty)
    if install_dir.exists() {
        let _ = std::fs::remove_dir(install_dir);
    }

    // 4. Remove from PATH
    remove_from_path(INSTALL_DIR)?;

    // 5. Broadcast setting change
    broadcast_setting_change();

    Ok(())
}

// ===== Hard link creation =====

#[cfg(windows)]
fn create_hard_link(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();

    // Use CreateHardLinkW from kernel32
    extern "system" {
        fn CreateHardLinkW(
            lpFileName: *const u16,
            lpExistingFileName: *const u16,
            lpSecurityAttributes: *const std::ffi::c_void,
        ) -> windows::Win32::Foundation::BOOL;
    }

    unsafe {
        let result = CreateHardLinkW(
            dst_wide.as_ptr(),
            src_wide.as_ptr(),
            std::ptr::null(),
        );
        if result.as_bool() {
            Ok(())
        } else {
            Err(format!("cannot create hard link {}: CreateHardLinkW failed", dst.display()))
        }
    }
}

#[cfg(not(windows))]
fn create_hard_link(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::hard_link(src, dst).map_err(|e| format!("cannot create hard link: {}", e))
}

// ===== PATH management (Registry) =====

#[cfg(windows)]
fn add_to_path(dir: &str) -> Result<(), String> {
    use windows::Win32::System::Registry::*;

    let key_wide = to_wide(ENV_KEY);
    let path_name = to_wide("Path");

    unsafe {
        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR(key_wide.as_ptr()),
            0,
            KEY_READ | KEY_WRITE,
            &mut hkey,
        );
        if result.is_err() {
            return Err(format!("cannot open registry key: error {}", result.0));
        }

        // Read current PATH
        let mut buf_len: u32 = 0;
        let mut value_type: REG_VALUE_TYPE = REG_VALUE_TYPE(0);
        let _ = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut buf_len),
        );

        if buf_len == 0 {
            // No PATH yet — just set it
            let new_path = to_wide(dir);
            let new_path_bytes: &[u8] = std::slice::from_raw_parts(
                new_path.as_ptr() as *const u8,
                (new_path.len() - 1) * 2  // exclude trailing null
            );
            let _ = RegSetValueExW(
                hkey,
                windows::core::PCWSTR(path_name.as_ptr()),
                0,
                REG_EXPAND_SZ,
                Some(new_path_bytes),
            );
            let _ = RegCloseKey(hkey);
            return Ok(());
        }

        // Read existing PATH into a buffer
        let mut buf = vec![0u8; buf_len as usize];
        let result = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut buf_len),
        );
        if result.is_err() {
            let _ = RegCloseKey(hkey);
            return Err(format!("cannot read PATH from registry: error {}", result.0));
        }

        // Convert buffer to UTF-16 string (skip trailing null)
        let len_wide = (buf_len as usize) / 2;
        let path_str: String = String::from_utf16_lossy(
            &std::slice::from_raw_parts(buf.as_ptr() as *const u16, len_wide)
        );
        // Trim trailing null if present
        let path_str = path_str.trim_end_matches('\0');

        // Check if dir is already in PATH
        let already_in = path_str.split(';').any(|p| {
            p.trim_end_matches('\\').eq_ignore_ascii_case(dir.trim_end_matches('\\'))
        });

        if already_in {
            let _ = RegCloseKey(hkey);
            return Ok(());
        }

        // Append dir to PATH
        let new_path = if path_str.is_empty() {
            dir.to_string()
        } else if path_str.ends_with(';') {
            format!("{}{}", path_str, dir)
        } else {
            format!("{};{}", path_str, dir)
        };

        let new_path_wide = to_wide(&new_path);
        let new_path_bytes: &[u8] = std::slice::from_raw_parts(
            new_path_wide.as_ptr() as *const u8,
            (new_path_wide.len() - 1) * 2  // exclude trailing null
        );
        let result = RegSetValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            0,
            REG_EXPAND_SZ,
            Some(new_path_bytes),
        );
        let _ = RegCloseKey(hkey);
        if result.is_err() {
            return Err(format!("cannot write PATH to registry: error {}", result.0));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn remove_from_path(dir: &str) -> Result<(), String> {
    use windows::Win32::System::Registry::*;

    let key_wide = to_wide(ENV_KEY);
    let path_name = to_wide("Path");

    unsafe {
        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR(key_wide.as_ptr()),
            0,
            KEY_READ | KEY_WRITE,
            &mut hkey,
        );
        if result.is_err() {
            return Err(format!("cannot open registry key: error {}", result.0));
        }

        let mut buf_len: u32 = 0;
        let mut value_type: REG_VALUE_TYPE = REG_VALUE_TYPE(0);
        let _ = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut buf_len),
        );

        if buf_len == 0 {
            let _ = RegCloseKey(hkey);
            return Ok(());
        }

        let mut buf = vec![0u8; buf_len as usize];
        let result = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut buf_len),
        );
        if result.is_err() {
            let _ = RegCloseKey(hkey);
            return Err(format!("cannot read PATH from registry: error {}", result.0));
        }

        let len_wide = (buf_len as usize) / 2;
        let path_str: String = String::from_utf16_lossy(
            &std::slice::from_raw_parts(buf.as_ptr() as *const u16, len_wide)
        );
        let path_str = path_str.trim_end_matches('\0');

        // Filter out our dir
        let new_path: Vec<&str> = path_str.split(';')
            .filter(|p| {
                !p.trim_end_matches('\\').eq_ignore_ascii_case(dir.trim_end_matches('\\'))
            })
            .collect();
        let new_path = new_path.join(";");

        let new_path_wide = to_wide(&new_path);
        let new_path_bytes: &[u8] = std::slice::from_raw_parts(
            new_path_wide.as_ptr() as *const u8,
            (new_path_wide.len() - 1) * 2
        );
        let result = RegSetValueExW(
            hkey,
            windows::core::PCWSTR(path_name.as_ptr()),
            0,
            REG_EXPAND_SZ,
            Some(new_path_bytes),
        );
        let _ = RegCloseKey(hkey);
        if result.is_err() {
            return Err(format!("cannot write PATH to registry: error {}", result.0));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn add_to_path(_dir: &str) -> Result<(), String> { Ok(()) }
#[cfg(not(windows))]
fn remove_from_path(_dir: &str) -> Result<(), String> { Ok(()) }

// ===== Broadcast WM_SETTINGCHANGE =====

#[cfg(windows)]
fn broadcast_setting_change() {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };
    use windows::Win32::Foundation::{WPARAM, LPARAM};

    let env_str = to_wide("Environment");
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(env_str.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            5000,
            None,
        );
    }
}

#[cfg(not(windows))]
fn broadcast_setting_change() {}
