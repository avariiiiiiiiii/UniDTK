//! Register as the current-user default file manager.
//!
//! This follows what Files, File Pilot, OneCommander and Total Commander
//! actually do — **HKCU\Software\Classes**, never HKCR:
//!   * `Directory` / `Drive` `shell\open\command` for double-click
//!   * empty `DelegateExecute` so Explorer's COM handler is skipped
//!   * CLSID `{52205fd8-…}` `OpenNewWindow` for Win+E / taskbar File Explorer
//!   * `Directory\Background` for "open this folder" from empty space
//!
//! HKCR writes need admin and can brick the machine-wide shell; HKCU overlays
//! them for this user only and is what those apps use in production.
//!
//! On non-Windows (Android) there is no registry and no default-file-manager
//! concept; every entry point is a no-op that succeeds.

#[cfg(windows)]
mod imp {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, REG_VALUE_TYPE,
    };

    const DIR_OPEN: &str = r"HKCU\Software\Classes\Directory\shell\open";
    const DIR_OPEN_CMD: &str = r"HKCU\Software\Classes\Directory\shell\open\command";
    const DRIVE_OPEN: &str = r"HKCU\Software\Classes\Drive\shell\open";
    const DRIVE_OPEN_CMD: &str = r"HKCU\Software\Classes\Drive\shell\open\command";
    const FOLDER_OPEN: &str = r"HKCU\Software\Classes\Folder\shell\open";
    const FOLDER_OPEN_CMD: &str = r"HKCU\Software\Classes\Folder\shell\open\command";
    const FOLDER_EXPLORE: &str = r"HKCU\Software\Classes\Folder\shell\explore";
    const FOLDER_EXPLORE_CMD: &str = r"HKCU\Software\Classes\Folder\shell\explore\command";
    const DIR_EXPLORE: &str = r"HKCU\Software\Classes\Directory\shell\explore";
    const DIR_EXPLORE_CMD: &str = r"HKCU\Software\Classes\Directory\shell\explore\command";
    const DRIVE_EXPLORE: &str = r"HKCU\Software\Classes\Drive\shell\explore";
    const DRIVE_EXPLORE_CMD: &str = r"HKCU\Software\Classes\Drive\shell\explore\command";
    const DIR_BG: &str = r"HKCU\Software\Classes\Directory\Background\shell\open";
    const DIR_BG_CMD: &str = r"HKCU\Software\Classes\Directory\Background\shell\open\command";
    const WIN_E: &str =
        r"HKCU\Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\OpenNewWindow";
    const WIN_E_CMD: &str =
        r"HKCU\Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\OpenNewWindow\command";
    const RECYCLE_OPEN: &str =
        r"HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open";
    const RECYCLE_OPEN_CMD: &str =
        r"HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command";
    const RECYCLE_EXPLORE: &str =
        r"HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\explore";
    const RECYCLE_EXPLORE_CMD: &str =
        r"HKCU\Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\explore\command";

    fn exe_path() -> Result<String, String> {
        std::env::current_exe()
            .map_err(|e| format!("current_exe: {e}"))
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn reg_value_matches(actual: Option<&str>, desired: &str) -> bool {
        actual == Some(desired)
    }

    fn reg_get_sz(key: &str, value_name: Option<&str>) -> Option<String> {
        let rel_key = key.strip_prefix(r"HKCU\").unwrap_or(key);
        let wide_key: Vec<u16> = rel_key.encode_utf16().chain(Some(0)).collect();
        let wide_val: Option<Vec<u16>> =
            value_name.map(|name| name.encode_utf16().chain(Some(0)).collect());
        let val_ptr = wide_val
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));

        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide_key.as_ptr()),
                0,
                KEY_READ,
                &mut hkey,
            )
            .is_err()
            {
                return None;
            }

            let mut val_type = REG_VALUE_TYPE::default();
            let mut data_size: u32 = 0;
            let size_status = RegQueryValueExW(
                hkey,
                val_ptr,
                None,
                Some(&mut val_type),
                None,
                Some(&mut data_size),
            );
            if size_status.is_err() || val_type != REG_SZ {
                let _ = RegCloseKey(hkey);
                return None;
            }
            if data_size == 0 {
                let _ = RegCloseKey(hkey);
                return Some(String::new());
            }

            let mut buffer = vec![0u16; (data_size as usize).div_ceil(2) + 1];
            let mut bytes_read = (buffer.len() * 2) as u32;
            let val_status = RegQueryValueExW(
                hkey,
                val_ptr,
                None,
                Some(&mut val_type),
                Some(buffer.as_mut_ptr() as *mut u8),
                Some(&mut bytes_read),
            );
            let _ = RegCloseKey(hkey);
            if val_status.is_err() || val_type != REG_SZ {
                return None;
            }

            let u16_len = (bytes_read as usize / 2).min(buffer.len());
            Some(
                String::from_utf16_lossy(&buffer[..u16_len])
                    .trim_end_matches('\0')
                    .to_string(),
            )
        }
    }

    fn reg_set(key: &str, value_name: Option<&str>, data: &str) -> Result<(), String> {
        let rel_key = key.strip_prefix(r"HKCU\").unwrap_or(key);
        let wide_key: Vec<u16> = rel_key.encode_utf16().chain(Some(0)).collect();
        let wide_data: Vec<u16> = data.encode_utf16().chain(Some(0)).collect();

        unsafe {
            let mut hkey = HKEY::default();
            let status = RegCreateKeyW(
                HKEY_CURRENT_USER,
                PCWSTR(wide_key.as_ptr()),
                &mut hkey,
            );
            if status.is_err() {
                return Err(format!("RegCreateKeyW error on {rel_key}: {status:?}"));
            }

            let data_bytes = std::slice::from_raw_parts(
                wide_data.as_ptr() as *const u8,
                wide_data.len() * 2,
            );

            let set_res = if let Some(name) = value_name {
                let wide_val: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                RegSetValueExW(
                    hkey,
                    PCWSTR(wide_val.as_ptr()),
                    0,
                    REG_SZ,
                    Some(data_bytes),
                )
            } else {
                RegSetValueExW(
                    hkey,
                    PCWSTR::null(),
                    0,
                    REG_SZ,
                    Some(data_bytes),
                )
            };

            let _ = RegCloseKey(hkey);

            if set_res.is_err() {
                return Err(format!("RegSetValueExW on {rel_key}: {set_res:?}"));
            }
        }
        Ok(())
    }

    /// Write `desired` only when missing or differing from the existing HKCU `REG_SZ` value.
    fn reg_ensure(key: &str, value_name: Option<&str>, desired: &str) -> Result<bool, String> {
        if reg_value_matches(reg_get_sz(key, value_name).as_deref(), desired) {
            return Ok(false);
        }
        reg_set(key, value_name, desired)?;
        Ok(true)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ShortcutSpec {
        target: String,
        arguments: String,
        working_dir: String,
        icon_path: String,
        icon_index: i32,
        description: String,
    }

    impl ShortcutSpec {
        fn matches(&self, actual: &Self) -> bool {
            self.target.eq_ignore_ascii_case(&actual.target)
                && self.arguments == actual.arguments
                && self.working_dir.eq_ignore_ascii_case(&actual.working_dir)
                && self.icon_path.eq_ignore_ascii_case(&actual.icon_path)
                && self.icon_index == actual.icon_index
                && self.description == actual.description
        }
    }

    struct ComGuard(bool);

    impl ComGuard {
        fn init_apartment() -> Result<Self, String> {
            use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self(true))
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self(false))
            } else {
                Err(format!("CoInitializeEx: {hr:?}"))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    windows::Win32::System::Com::CoUninitialize();
                }
            }
        }
    }

    fn utf16_z(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn read_shortcut_native(shortcut_path: &std::path::Path) -> Result<Option<ShortcutSpec>, String> {
        use windows::core::{Interface, HSTRING};
        use windows::Win32::System::Com::{
            CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

        if !shortcut_path.is_file() {
            return Ok(None);
        }

        let _com = ComGuard::init_apartment()?;
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance ShellLink: {e}"))?;
            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("cast IPersistFile: {e}"))?;
            let h_path = HSTRING::from(shortcut_path.to_string_lossy().as_ref());
            if persist.Load(&h_path, STGM_READ).is_err() {
                return Ok(None);
            }

            let mut target = vec![0u16; 1024];
            let mut arguments = vec![0u16; 2048];
            let mut working_dir = vec![0u16; 1024];
            let mut icon_path = vec![0u16; 1024];
            let mut description = vec![0u16; 1024];
            let mut icon_index: i32 = 0;

            if link
                .GetPath(&mut target, std::ptr::null_mut(), 0)
                .is_err()
                || link.GetArguments(&mut arguments).is_err()
                || link.GetWorkingDirectory(&mut working_dir).is_err()
                || link.GetIconLocation(&mut icon_path, &mut icon_index).is_err()
                || link.GetDescription(&mut description).is_err()
            {
                return Ok(None);
            }

            Ok(Some(ShortcutSpec {
                target: utf16_z(&target),
                arguments: utf16_z(&arguments),
                working_dir: utf16_z(&working_dir),
                icon_path: utf16_z(&icon_path),
                icon_index,
                description: utf16_z(&description),
            }))
        }
    }

    /// Create a Windows .lnk shortcut via native COM (IShellLinkW + IPersistFile).
    /// Completely in-process, zero child processes spawned, zero console window flashing.
    fn create_shortcut_native(
        shortcut_path: &std::path::Path,
        spec: &ShortcutSpec,
    ) -> Result<(), String> {
        use windows::core::{Interface, HSTRING, PCWSTR};
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, IPersistFile};
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

        let _com = ComGuard::init_apartment()?;
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance ShellLink: {e}"))?;

            let h_target = HSTRING::from(spec.target.as_str());
            let _ = link.SetPath(PCWSTR(h_target.as_ptr()));

            let h_args = HSTRING::from(spec.arguments.as_str());
            let _ = link.SetArguments(PCWSTR(h_args.as_ptr()));

            let h_dir = HSTRING::from(spec.working_dir.as_str());
            let _ = link.SetWorkingDirectory(PCWSTR(h_dir.as_ptr()));

            let h_icon = HSTRING::from(spec.icon_path.as_str());
            let _ = link.SetIconLocation(PCWSTR(h_icon.as_ptr()), spec.icon_index);

            let h_desc = HSTRING::from(spec.description.as_str());
            let _ = link.SetDescription(PCWSTR(h_desc.as_ptr()));

            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("cast IPersistFile: {e}"))?;

            let h_save = HSTRING::from(shortcut_path.to_string_lossy().as_ref());
            persist
                .Save(PCWSTR(h_save.as_ptr()), true)
                .map_err(|e| format!("IPersistFile::Save: {e}"))?;
        }
        Ok(())
    }

    /// Write `shortcut_path` only when missing or differing from `spec`.
    fn ensure_shortcut_native(
        shortcut_path: &std::path::Path,
        spec: &ShortcutSpec,
    ) -> Result<bool, String> {
        if let Ok(Some(existing)) = read_shortcut_native(shortcut_path) {
            if spec.matches(&existing) {
                return Ok(false);
            }
        }
        create_shortcut_native(shortcut_path, spec)?;
        Ok(true)
    }

    /// Add a per-user Start menu entry. Windows indexes `.lnk` files placed in
    /// FOLDERID_Programs (`%APPDATA%\Microsoft\Windows\Start Menu\Programs`).
    fn install_start_menu_shortcut(exe: &str) -> Result<bool, String> {
        let programs = dirs::data_dir()
            .ok_or_else(|| "cannot resolve roaming AppData".to_string())?
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs");
        std::fs::create_dir_all(&programs)
            .map_err(|e| format!("create Start menu Programs directory: {e}"))?;

        let shortcut = programs.join("UniDTK Explorer.lnk");
        let exe_path = std::path::Path::new(exe);
        let exe_dir = exe_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let spec = ShortcutSpec {
            target: exe.to_string(),
            arguments: "open".to_string(),
            working_dir: exe_dir.to_string_lossy().into_owned(),
            icon_path: exe.to_string(),
            icon_index: 0,
            description: "Open UniDTK Explorer inside the desktop shell".to_string(),
        };

        let changed = ensure_shortcut_native(&shortcut, &spec)?;
        if changed {
            unidtk_api::log(format!(
                "explorer: Start menu shortcut installed at {}",
                shortcut.display()
            ));
        }
        Ok(changed)
    }

    /// Overlay HKCU so folder/drive/Win+E open this app. Idempotent, no admin.
    pub fn install_as_default_file_manager() -> Result<(), String> {
        let exe = exe_path()?;
        let open_path = format!("\"{exe}\" open \"%1\"");
        let open_here = format!("\"{exe}\" open \"%V\"");
        let open_this_pc = format!("\"{exe}\" open");
        let open_recycle = format!("\"{exe}\" open \"::{{645FF040-5081-101B-9F08-00AA002F954E}}\"");

        let mut errors = Vec::new();
        let mut any_changed = false;
        // Empty DelegateExecute on both the verb and the command key disables
        // Explorer's IExecuteCommand so our command string is used (Files #16111).
        let mut ensure_open = |verb_key: &str, cmd_key: &str, command: &str| {
            for (key, name, val) in [
                (verb_key, Some("DelegateExecute"), ""),
                (cmd_key, None, command),
                (cmd_key, Some("DelegateExecute"), ""),
            ] {
                match reg_ensure(key, name, val) {
                    Ok(changed) => any_changed |= changed,
                    Err(e) => errors.push(e),
                }
            }
        };

        ensure_open(DIR_OPEN, DIR_OPEN_CMD, &open_path);
        ensure_open(DRIVE_OPEN, DRIVE_OPEN_CMD, &open_path);
        // Folder is the generic Shell folder ProgID (including many virtual-folder
        // launches), while the explore verbs cover callers that explicitly request
        // `explore` instead of the default `open` verb.
        ensure_open(FOLDER_OPEN, FOLDER_OPEN_CMD, &open_path);
        ensure_open(FOLDER_EXPLORE, FOLDER_EXPLORE_CMD, &open_path);
        ensure_open(DIR_EXPLORE, DIR_EXPLORE_CMD, &open_path);
        ensure_open(DRIVE_EXPLORE, DRIVE_EXPLORE_CMD, &open_path);
        ensure_open(DIR_BG, DIR_BG_CMD, &open_here);
        ensure_open(WIN_E, WIN_E_CMD, &open_this_pc);
        // Recycle Bin is a virtual shell folder and its command is sometimes
        // invoked without a useful `%1`, so pass the CLSID explicitly.
        ensure_open(RECYCLE_OPEN, RECYCLE_OPEN_CMD, &open_recycle);
        ensure_open(RECYCLE_EXPLORE, RECYCLE_EXPLORE_CMD, &open_recycle);

        match install_start_menu_shortcut(&exe) {
            Ok(changed) => any_changed |= changed,
            Err(e) => errors.push(e),
        }

        if errors.is_empty() {
            if any_changed {
                unidtk_api::log("explorer: HKCU default file manager registered");
            } else {
                unidtk_api::log("explorer: shortcut and HKCU file manager already up to date");
            }
            Ok(())
        } else {
            let joined = errors.join("; ");
            unidtk_api::log(format!("explorer: registry install partial: {joined}"));
            Err(joined)
        }
    }

    /// Remove HKCU shell overrides so native Explorer handles drives and folders.
    #[allow(dead_code)]
    pub fn uninstall_as_default_file_manager() -> Result<(), String> {
        let keys_to_delete = [
            r"Software\Classes\Directory\shell\open",
            r"Software\Classes\Directory\shell\explore",
            r"Software\Classes\Drive\shell\open",
            r"Software\Classes\Drive\shell\explore",
            r"Software\Classes\Folder\shell\open",
            r"Software\Classes\Folder\shell\explore",
            r"Software\Classes\Directory\Background\shell\open",
            r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}",
            r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}",
        ];

        for key in keys_to_delete {
            let wide: Vec<u16> = key.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()));
            }
        }
        unidtk_api::log("explorer: HKCU default file manager unregistered");
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{ensure_shortcut_native, reg_value_matches, ShortcutSpec};

        #[test]
        fn reg_value_matches_requires_exact_existing_value() {
            assert!(!reg_value_matches(None, ""));
            assert!(!reg_value_matches(Some("x"), ""));
            assert!(reg_value_matches(Some(""), ""));
            assert!(reg_value_matches(
                Some(r#""C:\Program Files\UniDTK\unidtk.exe" open "%1""#),
                r#""C:\Program Files\UniDTK\unidtk.exe" open "%1""#
            ));
            assert!(!reg_value_matches(
                Some(r#""C:\Other\unidtk.exe" open "%1""#),
                r#""C:\Program Files\UniDTK\unidtk.exe" open "%1""#
            ));
        }

        #[test]
        fn shortcut_spec_matching_and_temp_lnk_ensure_are_idempotent() {
            let dir = std::env::temp_dir().join(format!("unidtk_shortcut_test_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let lnk = dir.join("UniDTK Explorer.lnk");
            // Use existing system executable path so IShellLinkW preserves target verbatim.
            let exe = std::env::current_exe().unwrap();
            let exe_str = exe.to_string_lossy().into_owned();
            let dir_str = exe.parent().unwrap().to_string_lossy().into_owned();

            let spec = ShortcutSpec {
                target: exe_str.clone(),
                arguments: "open".into(),
                working_dir: dir_str.clone(),
                icon_path: exe_str.clone(),
                icon_index: 0,
                description: "Open UniDTK Explorer inside the desktop shell".into(),
            };

            assert!(ensure_shortcut_native(&lnk, &spec).unwrap());
            let mtime_first = std::fs::metadata(&lnk).unwrap().modified().unwrap();

            std::thread::sleep(std::time::Duration::from_millis(25));
            assert!(
                !ensure_shortcut_native(&lnk, &spec).unwrap(),
                "matching shortcut must not be rewritten"
            );
            let mtime_second = std::fs::metadata(&lnk).unwrap().modified().unwrap();
            assert_eq!(mtime_first, mtime_second);

            let updated_spec = ShortcutSpec {
                arguments: "open \"%1\"".into(),
                ..spec.clone()
            };
            assert!(!spec.matches(&updated_spec));
            assert!(ensure_shortcut_native(&lnk, &updated_spec).unwrap());
            assert!(!ensure_shortcut_native(&lnk, &updated_spec).unwrap());

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(windows)]
pub use imp::{install_as_default_file_manager, uninstall_as_default_file_manager};

/// Android: no registry, no default-file-manager concept. Succeeds as a no-op.
#[cfg(not(windows))]
pub fn install_as_default_file_manager() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub fn uninstall_as_default_file_manager() -> Result<(), String> {
    Ok(())
}
