//! Shared OTA manifest schema, SemVer comparison, canonical signing payload,
//! and Ed25519 signature verification/signing for both update platforms.
//!
//! Pure data + `ring` + `base64` (zero `redb`, zero Win32, zero module crates),
//! so `unidtk.exe` (kernel verifier), `udtk.exe` (release signer) and the Android
//! launcher (`libunidtk_android.so`) compile the exact same contract without drift.
//!
//! One release carries a Windows NSIS installer and, optionally, an Android APK in
//! the same Ed25519-signed payload: a manifest without an `android` asset keeps the
//! byte-identical `unidtk-ota-v1` payload (so already published v1 manifests stay
//! verifiable), while any manifest carrying one signs `unidtk-ota-v2`.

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

/// Android APK shipped by the same release as the Windows installer.
///
/// `version_code` is the Android `versionCode` (monotonic integer baked into the
/// APK manifest); it lets a hotfix bump the code without changing the SemVer.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OtaAndroidAsset {
    pub filename: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub version_code: u32,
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
    /// Optional Android payload of the same release; absent in v1 manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android: Option<OtaAndroidAsset>,
    pub signature: String,
}

/// Deterministic, domain-separated byte sequence covered by the Ed25519 signature.
///
/// Domain separation is versioned: a manifest with no Android asset keeps the
/// exact `unidtk-ota-v1` layout so previously published manifests remain valid,
/// while any manifest carrying an APK signs the wider `unidtk-ota-v2` layout.
pub fn canonical_signing_payload(m: &OtaManifest) -> String {
    let windows = format!(
        "version={}\ntag={}\nfilename={}\nurl={}\nsize={}\nsha256={}\n",
        m.version.trim(),
        m.tag.trim(),
        m.installer.filename.trim(),
        m.installer.url.trim(),
        m.installer.size,
        m.installer.sha256.trim().to_ascii_lowercase(),
    );
    match &m.android {
        None => format!("unidtk-ota-v1\n{windows}"),
        Some(apk) => format!(
            "unidtk-ota-v2\n{windows}android_filename={}\nandroid_url={}\nandroid_size={}\nandroid_sha256={}\nandroid_version_code={}\n",
            apk.filename.trim(),
            apk.url.trim(),
            apk.size,
            apk.sha256.trim().to_ascii_lowercase(),
            apk.version_code,
        ),
    }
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

/// Strict sanity check on an APK `filename`: same rules as
/// [`is_safe_installer_filename`], with a `.apk` suffix.
pub fn is_safe_apk_filename(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.len() <= 128
        && n.ends_with(".apk")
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
    if let Some(apk) = manifest.android.as_mut() {
        if !is_safe_apk_filename(&apk.filename) {
            return Err(format!("unsafe apk filename '{}'", apk.filename));
        }
        if apk.size == 0 || apk.size > 512 * 1024 * 1024 {
            return Err(format!("apk size out of range: {} bytes", apk.size));
        }
        if !is_sha256_hex(&apk.sha256) {
            return Err("apk sha256 must be 64 hex chars".into());
        }
        apk.sha256 = apk.sha256.to_ascii_lowercase();
    }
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
    if let Some(apk) = manifest.android.as_ref() {
        if !is_safe_apk_filename(&apk.filename) {
            return Err(format!("небезопасное имя APK: '{}'", apk.filename));
        }
        if apk.size == 0 || apk.size > 512 * 1024 * 1024 {
            return Err(format!("недопустимый размер APK: {} байт", apk.size));
        }
        if !is_sha256_hex(&apk.sha256) {
            return Err("некорректный SHA-256 APK в манифесте".into());
        }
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

/// Android upgrade decision: SemVer first, then the APK `versionCode`.
///
/// Unparseable versions and a genuinely older `candidate` are refused even when its
/// `versionCode` is higher; an equal SemVer advances only when both codes are known
/// (`> 0`) and the candidate code strictly grows — the hotfix-bump path.
#[allow(dead_code)]
pub fn is_newer_android(
    current_version: &str,
    current_version_code: u32,
    candidate_version: &str,
    candidate_version_code: u32,
) -> bool {
    match (SemVer::parse(current_version), SemVer::parse(candidate_version)) {
        (Some(current), Some(candidate)) => match candidate.cmp(&current) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => {
                candidate_version_code > 0
                    && current_version_code > 0
                    && candidate_version_code > current_version_code
            }
            std::cmp::Ordering::Less => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SEED: [u8; 32] = [0x42u8; 32];
    const WINDOWS_URL: &str = "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v0.2.0/UniDTK_0.2.0_x64-setup.exe";
    const ANDROID_URL: &str = "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v0.2.0/UniDTK-0.2.0-arm64.apk";

    fn installer_asset() -> OtaInstallerAsset {
        OtaInstallerAsset {
            filename: "UniDTK_0.2.0_x64-setup.exe".into(),
            url: WINDOWS_URL.into(),
            size: 24_000_000,
            sha256: "a".repeat(64),
        }
    }

    fn android_asset() -> OtaAndroidAsset {
        OtaAndroidAsset {
            filename: "UniDTK-0.2.0-arm64.apk".into(),
            url: ANDROID_URL.into(),
            size: 26_800_000,
            sha256: "c".repeat(64),
            version_code: 10200,
        }
    }

    /// Windows-only (v1) manifest: what every release published so far looks like.
    fn v1_manifest() -> OtaManifest {
        OtaManifest {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            published_at: "2026-12-29T12:00:00Z".into(),
            notes: "Faster startup and OTA updates".into(),
            installer: installer_asset(),
            android: None,
            signature: String::new(),
        }
    }

    /// Dual-platform (v2) manifest: Windows installer plus Android APK.
    fn v2_manifest() -> OtaManifest {
        OtaManifest {
            android: Some(android_asset()),
            ..v1_manifest()
        }
    }

    fn sign(manifest: &mut OtaManifest) -> [u8; 32] {
        sign_manifest_with_seed(manifest, &TEST_SEED)
            .unwrap()
            .try_into()
            .unwrap()
    }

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
    fn canonical_payload_v1_stays_byte_stable() {
        let expected = format!(
            "unidtk-ota-v1\nversion=0.2.0\ntag=v0.2.0\nfilename=UniDTK_0.2.0_x64-setup.exe\nurl={WINDOWS_URL}\nsize=24000000\nsha256={}\n",
            "a".repeat(64)
        );
        assert_eq!(canonical_signing_payload(&v1_manifest()), expected);
    }

    #[test]
    fn canonical_payload_v2_appends_android_fields() {
        let expected = format!(
            "unidtk-ota-v2\nversion=0.2.0\ntag=v0.2.0\nfilename=UniDTK_0.2.0_x64-setup.exe\nurl={WINDOWS_URL}\nsize=24000000\nsha256={}\nandroid_filename=UniDTK-0.2.0-arm64.apk\nandroid_url={ANDROID_URL}\nandroid_size=26800000\nandroid_sha256={}\nandroid_version_code=10200\n",
            "a".repeat(64),
            "c".repeat(64)
        );
        assert_eq!(canonical_signing_payload(&v2_manifest()), expected);
    }

    #[test]
    fn canonical_payload_normalizes_sha_case() {
        let mut manifest = v2_manifest();
        manifest.installer.sha256 = "A".repeat(64);
        manifest.android.as_mut().unwrap().sha256 = "C".repeat(64);
        let payload = canonical_signing_payload(&manifest);
        assert!(payload.contains(&format!("sha256={}", "a".repeat(64))));
        assert!(payload.contains(&format!("android_sha256={}", "c".repeat(64))));
    }

    #[test]
    fn ed25519_sign_verify_roundtrip_and_tamper_rejection() {
        let mut manifest = v1_manifest();
        let pub_key = sign(&mut manifest);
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
    fn dual_platform_manifest_signs_as_v2_and_verifies() {
        let mut manifest = v2_manifest();
        let pub_key = sign(&mut manifest);
        assert!(!manifest.signature.is_empty());
        assert!(canonical_signing_payload(&manifest).starts_with("unidtk-ota-v2\n"));
        verify_manifest_with_key(&manifest, &pub_key).expect("v2 dual manifest verifies");
        verify_manifest_with_key(&manifest, &pub_key).expect("v2 verification is repeatable");
    }

    #[test]
    fn android_field_tampering_is_rejected() {
        let mut manifest = v2_manifest();
        let pub_key = sign(&mut manifest);
        verify_manifest_with_key(&manifest, &pub_key).expect("baseline v2 verifies");

        let mutate = |f: &dyn Fn(&mut OtaManifest)| {
            let mut bad = manifest.clone();
            f(&mut bad);
            verify_manifest_with_key(&bad, &pub_key)
                .expect_err("tampered android field must be rejected")
        };

        // Signature-only tampering: structurally valid, cryptographically different.
        mutate(&|m| m.android.as_mut().unwrap().sha256 = "d".repeat(64));
        mutate(&|m| m.android.as_mut().unwrap().url = "https://evil.example/payload.apk".into());
        mutate(&|m| m.android.as_mut().unwrap().size += 1);
        mutate(&|m| m.android.as_mut().unwrap().filename = "UniDTK-0.2.1-arm64.apk".into());
        mutate(&|m| m.android.as_mut().unwrap().version_code += 1);

        // Structural tampering also trips the pre-signature validators.
        mutate(&|m| m.android.as_mut().unwrap().filename = "../evil.apk".into());
        mutate(&|m| m.android.as_mut().unwrap().filename = "payload.exe".into());
        mutate(&|m| m.android.as_mut().unwrap().size = 0);
        mutate(&|m| m.android.as_mut().unwrap().size = 512 * 1024 * 1024 + 1);
        mutate(&|m| m.android.as_mut().unwrap().sha256 = "nothex".into());
    }

    #[test]
    fn dropping_or_adding_android_without_resigning_is_rejected() {
        // A signed v2 manifest whose android block is stripped must not verify as v1.
        let mut dual = v2_manifest();
        let dual_key = sign(&mut dual);
        let mut stripped = dual.clone();
        stripped.android = None;
        assert!(verify_manifest_with_key(&stripped, &dual_key).is_err());

        // A signed v1 manifest with an android block bolted on must not verify as v2.
        let mut legacy = v1_manifest();
        let legacy_key = sign(&mut legacy);
        let mut padded = legacy.clone();
        padded.android = Some(android_asset());
        assert!(verify_manifest_with_key(&padded, &legacy_key).is_err());

        // The untouched counterparts still verify: v1 stays v1.
        verify_manifest_with_key(&legacy, &legacy_key).expect("v1 manifest still verifies");
        verify_manifest_with_key(&dual, &dual_key).expect("v2 manifest still verifies");
    }

    #[test]
    fn sign_rejects_unsafe_android_assets() {
        let mut manifest = v2_manifest();
        manifest.android.as_mut().unwrap().filename = "../evil.apk".into();
        assert!(sign_manifest_with_seed(&mut manifest, &TEST_SEED).is_err());

        let mut manifest = v2_manifest();
        manifest.android.as_mut().unwrap().size = 0;
        assert!(sign_manifest_with_seed(&mut manifest, &TEST_SEED).is_err());

        let mut manifest = v2_manifest();
        manifest.android.as_mut().unwrap().size = 512 * 1024 * 1024 + 1;
        assert!(sign_manifest_with_seed(&mut manifest, &TEST_SEED).is_err());

        let mut manifest = v2_manifest();
        manifest.android.as_mut().unwrap().sha256 = "zz".into();
        assert!(sign_manifest_with_seed(&mut manifest, &TEST_SEED).is_err());
    }

    #[test]
    fn sign_lowercases_android_sha256() {
        let mut manifest = v2_manifest();
        manifest.installer.sha256 = "A".repeat(64);
        manifest.android.as_mut().unwrap().sha256 = "C".repeat(64);
        let pub_key = sign(&mut manifest);
        assert_eq!(manifest.installer.sha256, "a".repeat(64));
        assert_eq!(manifest.android.as_ref().unwrap().sha256, "c".repeat(64));
        verify_manifest_with_key(&manifest, &pub_key).expect("normalized manifest verifies");
    }

    #[test]
    fn installer_filename_rejects_traversal_and_non_exe() {
        assert!(is_safe_installer_filename("UniDTK_0.2.0_x64-setup.exe"));
        assert!(!is_safe_installer_filename("../evil.exe"));
        assert!(!is_safe_installer_filename("sub\\setup.exe"));
        assert!(!is_safe_installer_filename("setup.bat"));
        assert!(!is_safe_installer_filename(""));
    }

    #[test]
    fn apk_filename_accepts_plain_names_and_rejects_traversal() {
        assert!(is_safe_apk_filename("UniDTK-0.2.0-arm64.apk"));
        assert!(is_safe_apk_filename("unidtk_0.2.0_arm64.apk"));
        assert!(is_safe_apk_filename("  UniDTK-0.2.0-arm64.apk  "));

        assert!(!is_safe_apk_filename("../evil.apk"));
        assert!(!is_safe_apk_filename("sub/evil.apk"));
        assert!(!is_safe_apk_filename("sub\\evil.apk"));
        assert!(!is_safe_apk_filename("C:evil.apk"));
        assert!(!is_safe_apk_filename("payload.exe"));
        assert!(!is_safe_apk_filename("payload.apk.exe"));
        assert!(!is_safe_apk_filename("payload.apks"));
        assert!(!is_safe_apk_filename(""));
        assert!(!is_safe_apk_filename("   "));
        assert!(!is_safe_apk_filename(&format!("{}.apk", "a".repeat(126))));
    }

    #[test]
    fn is_newer_android_orders_semver_then_version_code() {
        // SemVer wins outright.
        assert!(is_newer_android("1.2.0", 12, "1.3.0", 13));
        assert!(is_newer_android("1.2.0", 12, "1.2.1", 12));
        assert!(is_newer_android("1.2.0-beta.1", 5, "1.2.0", 5));

        // Equal SemVer: hotfix bump through versionCode.
        assert!(is_newer_android("1.2.0", 12, "1.2.0", 13));

        // Equal SemVer: no bump, stale codes, or unknown codes are not an upgrade.
        assert!(!is_newer_android("1.2.0", 12, "1.2.0", 12));
        assert!(!is_newer_android("1.2.0", 12, "1.2.0", 11));
        assert!(!is_newer_android("1.2.0", 0, "1.2.0", 13));
        assert!(!is_newer_android("1.2.0", 12, "1.2.0", 0));
        assert!(!is_newer_android("1.2.0", 0, "1.2.0", 0));

        // Downgrades are refused even when versionCode is far higher.
        assert!(!is_newer_android("1.2.0", 12, "1.1.9", 999));
        assert!(!is_newer_android("2.0.0", 20, "1.9.9", 9999));
        assert!(!is_newer_android("1.2.0", 12, "1.2.0-rc.1", 13));

        // Unparseable versions never upgrade.
        assert!(!is_newer_android("1.2.0", 12, "invalid", 13));
        assert!(!is_newer_android("invalid", 12, "1.2.0", 13));
    }

    #[test]
    fn serde_keeps_v1_json_android_free_and_reads_camel_case_android() {
        let v1 = serde_json::to_string(&v1_manifest()).unwrap();
        assert!(!v1.contains("android"));

        let v2 = serde_json::to_value(&v2_manifest()).unwrap();
        let apk = &v2["android"];
        assert_eq!(apk["filename"], "UniDTK-0.2.0-arm64.apk");
        assert_eq!(apk["versionCode"], 10200);
        assert_eq!(apk["sha256"], "c".repeat(64));

        // `versionCode` is optional in JSON and defaults to 0.
        let legacy_json = serde_json::json!({
            "filename": "UniDTK-0.2.0-arm64.apk",
            "url": ANDROID_URL,
            "size": 26_800_000u64,
            "sha256": "c".repeat(64),
        });
        let parsed: OtaAndroidAsset = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(parsed.version_code, 0);
    }
}
