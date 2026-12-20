use std::io;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "MagicDown";

/// Checks whether Magic Down daemon is registered in `HKCU\...\Run`.
pub fn is_autostart_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_READ)
        .ok()
        .and_then(|key| key.get_value::<String, _>(VALUE_NAME).ok())
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// Enables or disables Windows startup for `magicdown-daemon.exe --minimized`.
pub fn set_autostart(enabled: bool) -> io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey_with_flags(RUN_SUBKEY, KEY_WRITE)?;
    if enabled {
        let exe = std::env::current_exe()?;
        let cmd = format!("\"{}\" --minimized", exe.display());
        key.set_value(VALUE_NAME, &cmd)?;
    } else {
        match key.delete_value(VALUE_NAME) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
