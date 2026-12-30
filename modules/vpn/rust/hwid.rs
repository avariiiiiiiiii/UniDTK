//! The device headers a provider's device limit counts (Remnawave, docs.rw "HWID device
//! limit": `x-hwid` is the one it requires; `x-device-os`, `x-ver-os` and
//! `x-device-model` describe the device in its list). The id is made per provider host,
//! so two services cannot tell they serve one machine, and from the machine's own id, so
//! it stays the same across reinstalls and a reset of the module's data.

use std::sync::OnceLock;

use sha2::{Digest, Sha256};

const SALT: &str = "unidtk-vpn-hwid";

/// The id for one provider: 32 hex characters, inside Remnawave's `^[a-zA-Z0-9=-]{10,64}$`
/// (a value outside it is ignored as if absent).
pub fn hwid(secret: &str, host: &str) -> String {
    let digest = Sha256::digest(format!("{secret}|{SALT}|{}", host.to_ascii_lowercase()));
    digest.iter().take(16).map(|byte| format!("{byte:02x}")).collect()
}

/// The model as a header may carry it: printable ASCII, at most 64 characters, and "PC"
/// for the names firmware leaves when the maker filled in nothing.
#[cfg(windows)]
pub fn sanitize_model(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| (' '..='~').contains(c)).collect();
    let clean = clean.trim();
    const PLACEHOLDERS: [&str; 5] = ["system product name", "to be filled by o.e.m.", "default string", "not applicable", "none"];
    if clean.is_empty() || PLACEHOLDERS.contains(&clean.to_ascii_lowercase().as_str()) {
        return "PC".into();
    }
    clean.chars().take(64).collect()
}

struct Device {
    secret: String,
    os_version: String,
    model: String,
}

static DEVICE: OnceLock<Device> = OnceLock::new();

fn device() -> &'static Device {
    DEVICE.get_or_init(read_device)
}

/// The machine this module runs on. On Windows the machine's own id, version and BIOS
/// name are readable from the registry, and reading them is what keeps the device slot
/// stable across reinstalls and a reset of the module's data.
#[cfg(windows)]
fn read_device() -> Device {
    // Never a hash of nothing: without the machine's id every such machine would share
    // one device slot. The fallback is a random id the module keeps.
    let secret = registry::string(r"SOFTWARE\Microsoft\Cryptography", "MachineGuid")
        .or_else(|| super::settings::store().ok().and_then(|store| store.device_secret().ok()))
        .unwrap_or_else(random_secret);
    let version = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let os_version = match (
        registry::dword(version, "CurrentMajorVersionNumber"),
        registry::dword(version, "CurrentMinorVersionNumber"),
        registry::string(version, "CurrentBuildNumber"),
    ) {
        (Some(major), Some(minor), Some(build)) => format!("{major}.{minor}.{build}"),
        _ => "10.0".into(),
    };
    let model = sanitize_model(
        &registry::string(r"HARDWARE\DESCRIPTION\System\BIOS", "SystemProductName").unwrap_or_default(),
    );
    Device { secret, os_version, model }
}

/// Android has no registry at all: the secret is the one the module keeps in its own
/// store (`device_secret()`), the version is the system's own release string, and the
/// model is the product's name rather than a maker's of a tablet nobody sells.
#[cfg(target_os = "android")]
fn read_device() -> Device {
    let secret = super::settings::store()
        .ok()
        .and_then(|store| store.device_secret().ok())
        .unwrap_or_else(random_secret);
    Device {
        secret,
        os_version: android_release(),
        model: super::android_tun::DEVICE_MODEL.into(),
    }
}

/// A host that is neither: same kept secret, no version to report.
#[cfg(not(any(windows, target_os = "android")))]
fn read_device() -> Device {
    let secret = super::settings::store()
        .ok()
        .and_then(|store| store.device_secret().ok())
        .unwrap_or_else(random_secret);
    Device { secret, os_version: "unknown".into(), model: "PC".into() }
}

/// The Android release a provider's device list shows (`"16"`, or the API level when the
/// release string is not readable), from the system's own properties.
#[cfg(target_os = "android")]
fn android_release() -> String {
    let properties = std::fs::read_to_string("/system/build.prop").unwrap_or_default();
    let value = |key: &str| {
        properties
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    value("ro.build.version.release=")
        .or_else(|| value("ro.build.version.sdk="))
        .unwrap_or("Android")
        .to_string()
}

/// What `x-device-os` says: the platform the tunnel runs on, not the transport.
#[cfg(windows)]
const DEVICE_OS: &str = "Windows";
#[cfg(target_os = "android")]
const DEVICE_OS: &str = "Android";
#[cfg(not(any(windows, target_os = "android")))]
const DEVICE_OS: &str = "Linux";

/// 128 bits from the OS-seeded hasher, for a machine whose id cannot be read.
pub fn random_secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = || {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(), half())
}

/// A subscription's id: 8 hex characters of SHA-256 over this machine's secret and the
/// address. It keys the subscription's cache and its servers (`<id>/<tag>`), and does not
/// give the address away: the server list that carries it is served on the socket.
pub fn subscription_id(url: &str) -> String {
    subscription_id_with(&device().secret, url)
}

pub fn subscription_id_with(secret: &str, url: &str) -> String {
    let digest = Sha256::digest(format!("{secret}|unidtk-vpn-subscription|{url}"));
    digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect()
}

/// The id this machine sends to `host`, for the settings pane to show.
pub fn id_for(host: &str) -> String {
    hwid(&device().secret, host)
}

/// The headers for a request to `host`.
pub fn headers(host: &str) -> Vec<(&'static str, String)> {
    let device = device();
    vec![
        ("x-hwid", hwid(&device.secret, host)),
        ("x-device-os", DEVICE_OS.into()),
        ("x-ver-os", device.os_version.clone()),
        ("x-device-model", device.model.clone()),
    ]
}

/// Values under `HKEY_LOCAL_MACHINE`, read from the 64-bit view whatever the process is.
/// Windows only: no other platform has a registry, and no other platform's
/// [`read_device`] asks for one.
#[cfg(windows)]
mod registry {
    fn read(subkey: &str, value: &str, kind: windows::Win32::System::Registry::REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
        use windows::core::HSTRING;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_SUBKEY_WOW6464KEY};
        let mut data = vec![0u8; 1024];
        let mut size = data.len() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(subkey),
                &HSTRING::from(value),
                kind | RRF_SUBKEY_WOW6464KEY,
                None,
                Some(data.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status.is_err() {
            return None;
        }
        data.truncate(size as usize);
        Some(data)
    }

    pub fn string(subkey: &str, value: &str) -> Option<String> {
        let bytes = read(subkey, value, windows::Win32::System::Registry::RRF_RT_REG_SZ)?;
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        let text = String::from_utf16_lossy(&wide);
        let text = text.trim_end_matches('\0').trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    pub fn dword(subkey: &str, value: &str) -> Option<u32> {
        let bytes = read(subkey, value, windows::Win32::System::Registry::RRF_RT_REG_DWORD)?;
        bytes.get(..4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

#[cfg(test)]
#[path = "hwid_tests.rs"]
mod tests;
