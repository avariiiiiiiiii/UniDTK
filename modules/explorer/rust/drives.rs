#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DriveInfo {
    pub display: String,
    pub path: String,
    pub is_removable: bool,
    pub total_space: Option<u64>,
    pub free_space: Option<u64>,
}

/// The shell's parsing name of the Recycle Bin. `C:\$Recycle.Bin` is only its
/// storage on one drive and is shown as "$Recycle.Bin"; this name is the folder
/// Explorer shows.
#[cfg(windows)]
pub const RECYCLE_BIN: &str = "shell:RecycleBinFolder";

#[cfg(windows)]
pub fn get_all_drives() -> Result<Vec<DriveInfo>, String> {
    let mut drives = Vec::new();
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };

    for i in 0..26u32 {
        if (mask >> i) & 1 == 1 {
            let letter = (b'A' + i as u8) as char;
            let drive_path = format!("{}:\\", letter);

            let wide: Vec<u16> = std::ffi::OsString::from(&drive_path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let drive_type = unsafe {
                windows::Win32::Storage::FileSystem::GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr()))
            };

            let is_removable = drive_type == 2; // DRIVE_REMOVABLE

            let (total_space, free_space) = get_drive_space_info(&drive_path);

            let display = shell_display_name(&drive_path)
                .or_else(|| get_volume_label(&drive_path).map(|label| format!("{} ({})", label, drive_path)))
                .or_else(|| {
                    if drive_type == 4 {
                        // DRIVE_REMOTE (Network drive / mapped SMB share)
                        get_network_remote_path(letter)
                            .map(|unc| format!("{} ({})", unc, drive_path))
                            .or_else(|| Some(format!("Network Drive ({})", drive_path)))
                    } else if drive_type == 2 {
                        Some(format!("Removable Disk ({})", drive_path))
                    } else if drive_type == 3 {
                        Some(format!("Local Disk ({})", drive_path))
                    } else if drive_type == 5 {
                        Some(format!("CD/DVD Drive ({})", drive_path))
                    } else {
                        Some(format!("Drive ({})", drive_path))
                    }
                })
                .unwrap_or_else(|| drive_path.clone());

            drives.push(DriveInfo {
                display,
                path: drive_path,
                is_removable,
                total_space,
                free_space,
            });
        }
    }

    unidtk_api::log(format!("get_all_drives: {} drives", drives.len()));
    Ok(drives)
}

/// Android: the shared storage root plus the standard quick-access folders,
/// plus any mounted SD/USB volumes under `/storage/`.
#[cfg(not(windows))]
pub fn get_all_drives() -> Result<Vec<DriveInfo>, String> {
    const STORAGE_ROOT: &str = "/storage/emulated/0";
    let mut drives = Vec::new();

    let (total_space, free_space) = statvfs_space(STORAGE_ROOT);
    drives.push(DriveInfo {
        display: "Внутренняя память".to_string(),
        path: STORAGE_ROOT.to_string(),
        is_removable: false,
        total_space,
        free_space,
    });

    // Quick places that exist on this device.
    for (label, sub) in [
        ("Download", "Download"),
        ("Documents", "Documents"),
        ("Pictures", "Pictures"),
        ("Music", "Music"),
        ("DCIM", "DCIM"),
    ] {
        let path = format!("{STORAGE_ROOT}/{sub}");
        if std::path::Path::new(&path).is_dir() {
            let (total, free) = statvfs_space(&path);
            drives.push(DriveInfo {
                display: label.to_string(),
                path,
                is_removable: false,
                total_space: total,
                free_space: free,
            });
        }
    }

    // Mounted SD cards and USB drives appear as `/storage/XXXX-XXXX/` (volume UUID)
    // or `/storage/USB*` on some devices. Skip `emulated` (internal storage, already
    // listed above) and `self` (per-user symlink to the same internal storage).
    if let Ok(entries) = std::fs::read_dir("/storage") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "emulated" || name == "self" {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Skip symlinks that resolve back into /storage/emulated (e.g. /storage/sdcard).
            if let Ok(resolved) = path.canonicalize() {
                if resolved.starts_with("/storage/emulated") {
                    continue;
                }
            }
            let path_str = path.to_string_lossy().into_owned();
            let (total, free) = statvfs_space(&path_str);
            let display = if name.starts_with("USB") || name.starts_with("usb") {
                format!("USB Drive ({name})")
            } else {
                format!("SD Card ({name})")
            };
            drives.push(DriveInfo {
                display,
                path: path_str,
                is_removable: true,
                total_space: total,
                free_space: free,
            });
        }
    }

    unidtk_api::log(format!("get_all_drives (android): {} entries", drives.len()));
    Ok(drives)
}

/// Free/total bytes of the filesystem containing `path` via `statvfs(2)`.
#[cfg(not(windows))]
fn statvfs_space(path: &str) -> (Option<u64>, Option<u64>) {
    use std::ffi::CString;
    let Ok(c_path) = CString::new(path) else {
        return (None, None);
    };
    // SAFETY: `statvfs` writes into a valid, properly-sized `libc::statvfs`.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return (None, None);
    }
    let block_size = stat.f_frsize as u64;
    if block_size == 0 {
        return (None, None);
    }
    let total = stat.f_blocks.saturating_mul(block_size);
    let free = stat.f_bavail.saturating_mul(block_size);
    (Some(total), Some(free))
}

#[cfg(windows)]
pub fn get_raw_drive_letters() -> Result<Vec<String>, String> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    let mut drives = Vec::new();

    for i in 0..26u32 {
        if (mask >> i) & 1 == 1 {
            let letter = (b'A' + i as u8) as char;
            drives.push(format!("{}:\\", letter));
        }
    }

    Ok(drives)
}

#[cfg(not(windows))]
pub fn get_raw_drive_letters() -> Result<Vec<String>, String> {
    let mut roots = vec!["/storage/emulated/0".to_string()];
    // Include mounted SD/USB volumes under /storage/ (same filtering as get_all_drives).
    if let Ok(entries) = std::fs::read_dir("/storage") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "emulated" || name == "self" {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Ok(resolved) = path.canonicalize() {
                if resolved.starts_with("/storage/emulated") {
                    continue;
                }
            }
            roots.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(roots)
}

pub fn get_unmounted_volumes() -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
pub fn is_removable_drive(drive: &str) -> bool {
    let normalized = if drive.ends_with('\\') || drive.ends_with('/') {
        drive.to_string()
    } else {
        format!("{}\\", drive)
    };

    let wide: Vec<u16> = std::ffi::OsString::from(&normalized)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let drive_type = windows::Win32::Storage::FileSystem::GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr()));
        drive_type == 2 // DRIVE_REMOVABLE
    }
}

#[cfg(not(windows))]
pub fn is_removable_drive(drive: &str) -> bool {
    // On Android, anything under /storage/ that is not the emulated internal
    // storage is a removable volume (SD card or USB drive).
    let normalized = drive.trim_end_matches('/');
    if normalized == "/storage/emulated/0" || normalized.starts_with("/storage/emulated/") {
        return false;
    }
    normalized.starts_with("/storage/")
}

#[cfg(windows)]
fn get_drive_space_info(drive_path: &str) -> (Option<u64>, Option<u64>) {
    let wide: Vec<u16> = std::ffi::OsString::from(drive_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut free_bytes_available: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut _total_free_bytes: u64 = 0;

        let result = windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            windows::core::PCWSTR(wide.as_ptr()),
            Some(&mut free_bytes_available),
            Some(&mut total_bytes),
            Some(&mut _total_free_bytes),
        );

        if result.is_ok() && total_bytes > 0 {
            (Some(total_bytes), Some(free_bytes_available))
        } else {
            (None, None)
        }
    }
}

#[cfg(windows)]
fn get_network_remote_path(drive_letter: char) -> Option<String> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let local_name = format!("{}:", drive_letter);
    let wide_local: Vec<u16> = std::ffi::OsString::from(&local_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mpr = LoadLibraryW(w!("mpr.dll")).ok()?;
        type WNetGetConnectionWFn = unsafe extern "system" fn(
            lp_local_name: PCWSTR,
            lp_remote_name: *mut u16,
            lpn_length: *mut u32,
        ) -> u32;

        let proc_name = b"WNetGetConnectionW\0";
        let func_ptr = GetProcAddress(mpr, windows::core::PCSTR(proc_name.as_ptr()))?;
        let wnet_get_connection: WNetGetConnectionWFn = std::mem::transmute(func_ptr);

        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let res = wnet_get_connection(
            PCWSTR(wide_local.as_ptr()),
            buffer.as_mut_ptr(),
            &mut len,
        );

        if res == 0 {
            let zero_pos = buffer.iter().position(|&c| c == 0).unwrap_or(0);
            if zero_pos > 0 {
                let remote_path = String::from_utf16_lossy(&buffer[..zero_pos]).trim().to_string();
                if !remote_path.is_empty() {
                    return Some(remote_path);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn get_volume_label(drive_path: &str) -> Option<String> {
    let wide: Vec<u16> = std::ffi::OsString::from(drive_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut volume_name = [0u16; 256];
        let result = windows::Win32::Storage::FileSystem::GetVolumeInformationW(
            windows::core::PCWSTR(wide.as_ptr()),
            Some(&mut volume_name),
            None,
            None,
            None,
            None,
        );

        if result.is_ok() {
            let len = volume_name.iter().position(|&c| c == 0).unwrap_or(0);
            if len > 0 {
                let label = String::from_utf16_lossy(&volume_name[..len]).trim().to_string();
                if !label.is_empty() {
                    return Some(label);
                }
            }
        }
    }

    None
}

/// The name Windows Explorer shows for a path or a shell parsing name, in the
/// user's language: "Рабочий стол", "Корзина", "Локальный диск (C:)". `None` when
/// the shell does not know it.
#[cfg(windows)]
pub fn shell_display_name(path: &str) -> Option<String> {
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};

    let wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().chain(std::iter::once(0)).collect();
    // The shell needs COM on the calling thread. These calls run on blocking
    // workers, so the apartment is entered and left here; a thread that already
    // has another mode (RPC_E_CHANGED_MODE) is used as it is.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let name = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItem>(windows::core::PCWSTR(wide.as_ptr()), None)
            .and_then(|item| item.GetDisplayName(SIGDN_NORMALDISPLAY))
            .ok()
            .map(|text| {
                let name = text.to_string().unwrap_or_default();
                CoTaskMemFree(Some(text.0 as *const _));
                name
            })
    };
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    name.filter(|name| !name.is_empty())
}

/// On Android there is no shell namespace; the last path component is the name.
#[cfg(not(windows))]
pub fn shell_display_name(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::shell_display_name;

    #[test]
    fn the_shell_names_the_system_drive_and_nothing_for_a_missing_path() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into()) + "\\";
        let name = shell_display_name(&system).expect("the system drive has a shell name");
        assert!(name.contains(&system[..2]), "{name} names {system}");
        assert_eq!(shell_display_name(r"Z:\no\such\folder\here"), None);
    }

    #[test]
    fn the_recycle_bin_has_its_explorer_name_not_its_storage_name() {
        let name = shell_display_name(super::RECYCLE_BIN).expect("the shell knows the Recycle Bin");
        assert_ne!(name, "$Recycle.Bin");
        eprintln!("recycle bin: {name}");
    }
}
