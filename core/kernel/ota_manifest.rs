//! Shared OTA manifest schema, SemVer comparison, canonical signing payload,
//! and Ed25519 signature verification/signing.
//!
//! Pure data + `ring` + `base64` (zero `redb`, zero Win32, zero module crates),
//! so both `unidtk.exe` (kernel verifier) and `udtk.exe` (release signer) compile
//! the exact same contract without drift.

use base64::Engine as _;
use ring::signature::{self, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

/// Compiled-in 32-byte Ed25519 public key for verifying official UniDTK OTA releases.
/// Matching private signing seed lives outside the repository (`%USERPROFILE%\.unidtk\ota-signing.key`).
pub const OTA_PUBLIC_KEY: [u8; 32] = [
    0x6c, 0xfc, 0x38, 0x1a, 0xea, 0x55, 0x36, 0xc9,
    0x93, 0x55, 0xf9, 0x77, 0xa8, 0x2b, 0x2e, 0x96,
    0x28, 0xf5, 0x6d, 0x17, 0x05, 0xdd, 0xb2, 0x5d,
    0x7e, 0x68, 0xd5, 0x0b, 0x19, 0x92, 0x45, 0x67,
];

/// Default public GitHub Releases manifest URL (no API rate limits).
#[allow(dead_code)]
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/avariiiiiiiiii/UniDTK/releases/latest/download/ota-manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OtaInstallerAsset {
    pub filename: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OtaManifest {
    pub version: String,
    pub tag: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub notes: String,
    pub installer: OtaInstallerAsset,
    pub signature: String,
}

/// Deterministic, domain-separated byte sequence covered by the Ed25519 signature.
pub fn canonical_signing_payload(m: &OtaManifest) -> String {
    format!(
        "unidtk-ota-v1\nversion={}\ntag={}\nfilename={}\nurl={}\nsize={}\nsha256={}\n",
        m.version.trim(),
        m.tag.trim(),
        m.installer.filename.trim(),
        m.installer.url.trim(),
        m.installer.size,
        m.installer.sha256.trim().to_ascii_lowercase(),
    )
}

/// Strict sanity check on `filename`: single safe filename, `.exe` suffix, no traversal.
pub fn is_safe_installer_filename(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= 128
        && n.ends_with(".exe")
        && !n.contains('/')
        && !n.contains('\\')
        && !n.contains("..")
        && !n.contains(':')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Signs `manifest` in place using a raw 32-byte Ed25519 seed.
#[allow(dead_code)]
pub fn sign_manifest_with_seed(manifest: &mut OtaManifest, seed: &[u8; 32]) -> Result<Vec<u8>, String> {
    if !is_safe_installer_filename(&manifest.installer.filename) {
        return Err(format!(
            "unsafe installer filename '{}'",
            manifest.installer.filename
        ));
    }
    if !is_sha256_hex(&manifest.installer.sha256) {
        return Err("installer sha256 must be 64 hex chars".into());
    }
    manifest.installer.sha256 = manifest.installer.sha256.to_ascii_lowercase();
    let kp = Ed25519KeyPair::from_seed_unchecked(seed)
        .map_err(|e| format!("invalid Ed25519 seed: {e}"))?;
    let payload = canonical_signing_payload(manifest);
    let sig = kp.sign(payload.as_bytes());
    manifest.signature = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());
    Ok(kp.public_key().as_ref().to_vec())
}

/// Verifies `manifest` structural safety and its Ed25519 signature against `public_key`.
pub fn verify_manifest_with_key(manifest: &OtaManifest, public_key: &[u8; 32]) -> Result<(), String> {
    SemVer::parse(&manifest.version)
        .ok_or_else(|| format!("некорректная версия в манифесте: '{}'", manifest.version))?;
    if !is_safe_installer_filename(&manifest.installer.filename) {
        return Err(format!(
            "небезопасное имя установщика: '{}'",
            manifest.installer.filename
        ));
    }
    if manifest.installer.size == 0 || manifest.installer.size > 512 * 1024 * 1024 {
        return Err(format!(
            "недопустимый размер установщика: {} байт",
            manifest.installer.size
        ));
    }
    if !is_sha256_hex(&manifest.installer.sha256) {
        return Err("некорректный SHA-256 в манифесте".into());
    }
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(manifest.signature.trim())
        .map_err(|e| format!("некорректная base64-подпись Ed25519: {e}"))?;
    if sig_bytes.len() != 64 {
        return Err(format!(
            "неверная длина подписи Ed25519 ({} байт, ожидалось 64)",
            sig_bytes.len()
        ));
    }
    let payload = canonical_signing_payload(manifest);
    UnparsedPublicKey::new(&signature::ED25519, public_key)
        .verify(payload.as_bytes(), &sig_bytes)
        .map_err(|_| "подпись Ed25519 манифеста недействительна".to_string())
}

/// Verifies `manifest` against the compiled-in official [`OTA_PUBLIC_KEY`].
#[allow(dead_code)]
pub fn verify_manifest(manifest: &OtaManifest) -> Result<(), String> {
    verify_manifest_with_key(manifest, &OTA_PUBLIC_KEY)
}

/// Minimal strict SemVer (`major.minor.patch[-pre]`) for upgrade/downgrade ordering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some(_) => return None,
            None => (s, None),
        };
        let core = core.split('+').next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Returns `true` strictly when `candidate` is newer than `current` (refuses downgrades).
#[allow(dead_code)]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (SemVer::parse(current), SemVer::parse(candidate)) {
        (Some(c), Some(n)) => n > c,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_refuses_downgrades_and_orders_prereleases() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("0.1.0", "invalid"));
    }

    #[test]
    fn ed25519_sign_verify_roundtrip_and_tamper_rejection() {
        let seed = [0x42u8; 32];
        let mut manifest = OtaManifest {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            published_at: "2026-12-29T12:00:00Z".into(),
            notes: "Faster startup and OTA updates".into(),
            installer: OtaInstallerAsset {
                filename: "UniDTK_0.2.0_x64-setup.exe".into(),
                url: "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v0.2.0/UniDTK_0.2.0_x64-setup.exe".into(),
                size: 24_000_000,
                sha256: "a".repeat(64),
            },
            signature: String::new(),
        };
        let pub_vec = sign_manifest_with_seed(&mut manifest, &seed).unwrap();
        let pub_key: [u8; 32] = pub_vec.try_into().unwrap();
        verify_manifest_with_key(&manifest, &pub_key).expect("valid signature passes");

        // Tampering with SHA-256, URL, size, or version must fail verification.
        let mut bad_sha = manifest.clone();
        bad_sha.installer.sha256 = "b".repeat(64);
        assert!(verify_manifest_with_key(&bad_sha, &pub_key).is_err());

        let mut bad_url = manifest.clone();
        bad_url.installer.url = "https://evil.example/setup.exe".into();
        assert!(verify_manifest_with_key(&bad_url, &pub_key).is_err());

        let mut bad_size = manifest.clone();
        bad_size.installer.size += 1;
        assert!(verify_manifest_with_key(&bad_size, &pub_key).is_err());

        // Wrong public key must also fail.
        assert!(verify_manifest_with_key(&manifest, &OTA_PUBLIC_KEY).is_err());
    }

    #[test]
    fn installer_filename_rejects_traversal_and_non_exe() {
        assert!(is_safe_installer_filename("UniDTK_0.2.0_x64-setup.exe"));
        assert!(!is_safe_installer_filename("../evil.exe"));
        assert!(!is_safe_installer_filename("sub\\setup.exe"));
        assert!(!is_safe_installer_filename("setup.bat"));
        assert!(!is_safe_installer_filename(""));
    }
}
