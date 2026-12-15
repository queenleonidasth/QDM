//! Per-user "Launch at Windows startup" via `HKCU\...\CurrentVersion\Run`.
//!
//! No admin rights required. Also respects (and clears when re-enabling) the
//! Task Manager / Settings > Apps > Startup toggle stored under
//! `Explorer\StartupApproved\Run`, so QDM's switch always reflects reality.

use anyhow::Result;

pub const VALUE_NAME: &str = "QDM";
pub const BACKGROUND_ARG: &str = "--background";

/// Preferred executable to register: the installed copy if present, otherwise the
/// currently running binary (dev builds).
pub fn target_exe() -> Option<std::path::PathBuf> {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let p = std::path::PathBuf::from(local)
            .join("Programs")
            .join("QDM")
            .join("qdm-gui.exe");
        if p.exists() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let is_gui = exe
        .file_name()
        .and_then(|s| s.to_str())
        .map(|n| n.eq_ignore_ascii_case("qdm-gui.exe"))
        .unwrap_or(false);
    if is_gui {
        return Some(exe);
    }
    let sibling = exe.parent()?.join("qdm-gui.exe");
    sibling.exists().then_some(sibling)
}

pub fn command_line(minimized: bool) -> Option<String> {
    let exe = target_exe()?;
    let mut cmd = format!("\"{}\"", exe.display());
    if minimized {
        cmd.push(' ');
        cmd.push_str(BACKGROUND_ARG);
    }
    Some(cmd)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use anyhow::bail;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED_KEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn open(path: &str, access: u32) -> Option<Key> {
        let p = wide(path);
        let mut h: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, p.as_ptr(), 0, access, &mut h) };
        (rc == 0).then_some(Key(h))
    }

    fn read_value(key_path: &str) -> Option<Vec<u8>> {
        let key = open(key_path, KEY_QUERY_VALUE)?;
        let name = wide(VALUE_NAME);
        let mut ty = 0u32;
        let mut len = 0u32;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(buf)
    }

    fn delete_value(key_path: &str) {
        if let Some(key) = open(key_path, KEY_SET_VALUE) {
            let name = wide(VALUE_NAME);
            unsafe {
                RegDeleteValueW(key.0, name.as_ptr());
            }
        }
    }

    /// Registered command line in the Run key (if any).
    pub fn registered_command() -> Option<String> {
        let raw = read_value(RUN_KEY)?;
        let u16s: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    }

    /// True if the user disabled QDM from Task Manager / Settings > Startup.
    fn disabled_by_shell() -> bool {
        // First byte: 0x02/0x06 = enabled, 0x03/0x07 (odd) = disabled.
        read_value(APPROVED_KEY)
            .and_then(|v| v.first().copied())
            .map(|b| b & 1 == 1)
            .unwrap_or(false)
    }

    pub fn is_enabled() -> bool {
        registered_command().is_some() && !disabled_by_shell()
    }

    pub fn apply(enabled: bool, minimized: bool) -> Result<()> {
        if !enabled {
            delete_value(RUN_KEY);
            return Ok(());
        }
        let Some(cmd) = command_line(minimized) else {
            bail!("cannot locate qdm-gui.exe to register for startup");
        };
        let Some(key) = open(RUN_KEY, KEY_SET_VALUE) else {
            bail!("cannot open HKCU Run key");
        };
        let name = wide(VALUE_NAME);
        let data = wide(&cmd);
        let rc = unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        };
        if rc != 0 {
            bail!("failed to write startup entry (error {rc})");
        }
        // Clear a stale Task Manager "Disabled" flag so turning it on in QDM really works.
        delete_value(APPROVED_KEY);
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn registered_command() -> Option<String> {
        None
    }
    pub fn is_enabled() -> bool {
        false
    }
    pub fn apply(_enabled: bool, _minimized: bool) -> Result<()> {
        Ok(())
    }
}

pub use imp::{apply, is_enabled, registered_command};

/// Whether the currently registered entry launches minimized (`--background`).
pub fn registered_minimized() -> Option<bool> {
    registered_command().map(|c| c.contains(BACKGROUND_ARG))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Touches the real HKCU Run key, so it is opt-in:
    /// `cargo test --lib autostart -- --ignored`. Restores the original state.
    #[test]
    #[ignore]
    fn roundtrip_enable_minimized_then_restore() {
        let original = registered_command();
        let original_enabled = is_enabled();

        apply(true, true).unwrap();
        assert!(is_enabled());
        assert_eq!(registered_minimized(), Some(true));
        assert!(registered_command().unwrap().ends_with("\" --background"));

        apply(true, false).unwrap();
        assert_eq!(registered_minimized(), Some(false));

        apply(false, true).unwrap();
        assert!(!is_enabled());
        assert!(registered_command().is_none());

        if original.is_some() {
            apply(true, original.unwrap().contains(BACKGROUND_ARG)).unwrap();
            assert_eq!(is_enabled(), original_enabled || is_enabled());
        }
    }
}
