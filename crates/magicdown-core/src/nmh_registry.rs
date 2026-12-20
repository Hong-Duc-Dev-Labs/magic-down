use crate::db::default_app_data_dir;
use magicdown_protocol::{CHROME_EXTENSION_ID, FIREFOX_EXTENSION_ID, NMH_HOST_NAME};
use serde_json::json;
use std::path::{Path, PathBuf};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

/// Result of writing Native Messaging manifests and registering HKCU browser keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NmhRegistrationReport {
    pub manifest_dir: PathBuf,
    pub chrome_manifest: PathBuf,
    pub firefox_manifest: PathBuf,
    pub nmh_exe: PathBuf,
    pub browsers: Vec<String>,
}

/// Directory storing generated Native Messaging Host manifest JSON files:
/// `%LOCALAPPDATA%\MagicDown\nmh\`.
pub fn nmh_manifest_dir() -> PathBuf {
    default_app_data_dir().join("nmh")
}

/// Resolves the sibling `magicdown-nmh.exe` path next to the current executable.
pub fn resolve_nmh_exe_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("magicdown-nmh.exe");
        if sibling.is_file() {
            return sibling;
        }
        return sibling;
    }
    PathBuf::from("magicdown-nmh.exe")
}

/// Writes `magicdown-nmh-chrome.json` and `magicdown-nmh-firefox.json` into `manifest_dir`.
pub fn write_nmh_manifests(
    manifest_dir: &Path,
    nmh_exe: &Path,
) -> std::io::Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(manifest_dir)?;

    let exe_str = nmh_exe.to_string_lossy().into_owned();

    let chrome_manifest = manifest_dir.join("magicdown-nmh-chrome.json");
    let chrome_json = json!({
        "name": NMH_HOST_NAME,
        "description": "Magic Down Native Messaging Host",
        "path": exe_str,
        "type": "stdio",
        "allowed_origins": [
            format!("chrome-extension://{CHROME_EXTENSION_ID}/")
        ]
    });
    std::fs::write(
        &chrome_manifest,
        serde_json::to_vec_pretty(&chrome_json).map_err(std::io::Error::other)?,
    )?;

    let firefox_manifest = manifest_dir.join("magicdown-nmh-firefox.json");
    let firefox_json = json!({
        "name": NMH_HOST_NAME,
        "description": "Magic Down Native Messaging Host",
        "path": exe_str,
        "type": "stdio",
        "allowed_extensions": [
            FIREFOX_EXTENSION_ID
        ]
    });
    std::fs::write(
        &firefox_manifest,
        serde_json::to_vec_pretty(&firefox_json).map_err(std::io::Error::other)?,
    )?;

    Ok((chrome_manifest, firefox_manifest))
}

const CHROMIUM_REG_TARGETS: &[(&str, &str)] = &[
    (
        "Chrome",
        r"Software\Google\Chrome\NativeMessagingHosts\com.magicdown.host",
    ),
    (
        "Edge",
        r"Software\Microsoft\Edge\NativeMessagingHosts\com.magicdown.host",
    ),
    (
        "Brave",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.magicdown.host",
    ),
    (
        "Vivaldi",
        r"Software\Vivaldi\NativeMessagingHosts\com.magicdown.host",
    ),
    (
        "Opera",
        r"Software\Opera Software\Opera Stable\NativeMessagingHosts\com.magicdown.host",
    ),
];

const FIREFOX_REG_KEY: &str = r"Software\Mozilla\NativeMessagingHosts\com.magicdown.host";

/// Writes manifests and registers `HKCU` Native Messaging Host keys for Chrome, Edge,
/// Brave, Vivaldi, Opera, and Firefox (no admin privileges required).
pub fn register_native_messaging_hosts(
    nmh_exe_override: Option<&Path>,
) -> std::io::Result<NmhRegistrationReport> {
    let manifest_dir = nmh_manifest_dir();
    let nmh_exe = nmh_exe_override
        .map(Path::to_path_buf)
        .unwrap_or_else(resolve_nmh_exe_path);

    let (chrome_manifest, firefox_manifest) = write_nmh_manifests(&manifest_dir, &nmh_exe)?;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let chrome_str = chrome_manifest.to_string_lossy().into_owned();
    let firefox_str = firefox_manifest.to_string_lossy().into_owned();
    let mut browsers = Vec::new();

    for (label, subkey) in CHROMIUM_REG_TARGETS {
        let (key, _) = hkcu.create_subkey(subkey)?;
        key.set_value("", &chrome_str)?;
        browsers.push((*label).to_string());
    }

    let (ff_key, _) = hkcu.create_subkey(FIREFOX_REG_KEY)?;
    ff_key.set_value("", &firefox_str)?;
    browsers.push("Firefox".to_string());

    Ok(NmhRegistrationReport {
        manifest_dir,
        chrome_manifest,
        firefox_manifest,
        nmh_exe,
        browsers,
    })
}

/// Removes `HKCU` Native Messaging Host registry entries for all supported browsers.
pub fn unregister_native_messaging_hosts() -> std::io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for (_, subkey) in CHROMIUM_REG_TARGETS {
        let _ = hkcu.delete_subkey_all(subkey);
    }
    let _ = hkcu.delete_subkey_all(FIREFOX_REG_KEY);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn writes_valid_chrome_and_firefox_nmh_manifests() {
        let dir = std::env::temp_dir().join(format!("magicdown-nmh-test-{}", Uuid::now_v7()));
        let exe = PathBuf::from(r"C:\Program Files\MagicDown\magicdown-nmh.exe");

        let (chrome_path, firefox_path) = write_nmh_manifests(&dir, &exe).unwrap();
        let chrome_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&chrome_path).unwrap()).unwrap();
        let firefox_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&firefox_path).unwrap()).unwrap();

        assert_eq!(chrome_val["name"], NMH_HOST_NAME);
        assert_eq!(chrome_val["type"], "stdio");
        assert_eq!(
            chrome_val["path"],
            r"C:\Program Files\MagicDown\magicdown-nmh.exe"
        );
        assert_eq!(
            chrome_val["allowed_origins"][0],
            format!("chrome-extension://{CHROME_EXTENSION_ID}/")
        );

        assert_eq!(firefox_val["name"], NMH_HOST_NAME);
        assert_eq!(firefox_val["type"], "stdio");
        assert_eq!(firefox_val["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
