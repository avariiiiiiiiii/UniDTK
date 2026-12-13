//! Shared Russian direct-routing policy for both bundled VPN engines
//! (`sing-box` and native `Xray`).
//!
//! `ru_ipv4.bin` holds the official RIPE NCC `RU` IPv4 allocations collapsed
//! into minimal sorted 5-byte `[a, b, c, d, prefix_len]` records (~42 KiB),
//! embedded directly so both `unidtk.exe` and elevated `vpn-helper.exe` share
//! one tamper-free source of truth without extra files in Program Files
//! (`r[install.program-files-read-only]`, `r[install.embed-or-bundle]`).
//! Regenerate with `opt/singbox/update-ru-cidrs.ps1`.

#[cfg(test)]
use std::net::Ipv4Addr;

/// Packed 5-byte `[a, b, c, d, prefix_len]` records from RIPE NCC `RU` IPv4 allocations.
const RU_IPV4_BIN: &[u8] = include_bytes!("ru_ipv4.bin");

/// Top-level Russian zones and high-traffic Russian services/CDNs hosted under
/// non-`.ru` TLDs. Any other `.com`/`.net` asset hosted on a Russian IP (such
/// as `api.flocktory.com` on Yandex Cloud) is caught by [`ipv4_cidrs`].
pub(crate) const RU_TLDS: &[&str] = &["ru", "xn--p1ai", "su"];

pub(crate) const RU_EXTRA_DOMAINS: &[&str] = &[
    "yandex.net",
    "yastatic.net",
    "yandex.com",
    "yandex.by",
    "yandex.kz",
    "vk.com",
    "vk.me",
    "userapi.com",
    "vkuservideo.net",
    "vkuser.net",
    "vk-cdn.net",
    "mycdn.me",
    "ozonusercontent.com",
    "wbstatic.net",
    "avito.st",
    "2gis.com",
    "reg.cloud",
    "flocktory.com",
    "artfut.com",
    "ekacvda.com",
    "sberbank.com",
    "tinkoff.com",
    "tbank.com",
];

/// Domestic TCP DNS resolvers for Russian domains (fast direct resolution and
/// Russian GeoDNS answers; never used as fallback for foreign domains).
pub(crate) const RU_DNS_PRIMARY: &str = "77.88.8.8";
pub(crate) const RU_DNS_SECONDARY: &str = "77.88.8.1";

/// Foreign TCP DNS resolvers reached exclusively through the proxy outbound.
pub(crate) const PROXY_DNS_PRIMARY: &str = "8.8.8.8";
pub(crate) const PROXY_DNS_SECONDARY: &str = "1.1.1.1";

/// Xray `domain:` matchers (`domain:ru`, `domain:vk.com`, ...).
pub(crate) fn xray_domains() -> Vec<String> {
    RU_TLDS
        .iter()
        .chain(RU_EXTRA_DOMAINS.iter())
        .map(|d| format!("domain:{d}"))
        .collect()
}

/// sing-box `domain_suffix` matchers (`.ru`/`.xn--p1ai`/`.su` for TLDs, bare
/// apex labels like `vk.com` for multi-label domains so both apex and
/// subdomains match).
pub(crate) fn singbox_domain_suffixes() -> Vec<String> {
    RU_TLDS
        .iter()
        .map(|tld| format!(".{tld}"))
        .chain(RU_EXTRA_DOMAINS.iter().map(|d| (*d).to_string()))
        .collect()
}

/// Decoded Russian IPv4 CIDRs formatted as `"a.b.c.d/len"`.
pub(crate) fn ipv4_cidrs() -> Vec<String> {
    let mut out = Vec::with_capacity(RU_IPV4_BIN.len() / 5);
    for chunk in RU_IPV4_BIN.chunks_exact(5) {
        out.push(format!(
            "{}.{}.{}.{}/{}",
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4]
        ));
    }
    out
}

/// Binary-search check against the packed sorted RU IPv4 CIDR table.
#[cfg(test)]
pub(crate) fn contains_ipv4(ip: Ipv4Addr) -> bool {
    let needle = u32::from(ip);
    let count = RU_IPV4_BIN.len() / 5;
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = mid * 5;
        let start = u32::from_be_bytes([
            RU_IPV4_BIN[off],
            RU_IPV4_BIN[off + 1],
            RU_IPV4_BIN[off + 2],
            RU_IPV4_BIN[off + 3],
        ]);
        let prefix = RU_IPV4_BIN[off + 4];
        let mask = if prefix == 0 { 0 } else { !0u32 << (32 - prefix) };
        let end = start | !mask;
        if needle < start {
            hi = mid;
        } else if needle > end {
            lo = mid + 1;
        } else {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_ru_ipv4_table_is_well_formed_sorted_and_non_overlapping() {
        assert_eq!(RU_IPV4_BIN.len() % 5, 0, "ru_ipv4.bin must be 5-byte aligned");
        let count = RU_IPV4_BIN.len() / 5;
        assert!(count >= 5_000, "unexpectedly small RU table: {count}");
        assert_eq!(ipv4_cidrs().len(), count);

        let mut prev_end: Option<u32> = None;
        for chunk in RU_IPV4_BIN.chunks_exact(5) {
            let ip = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let prefix = chunk[4];
            assert!((8..=32).contains(&prefix), "invalid prefix /{prefix}");
            let mask = if prefix == 0 { 0 } else { !0u32 << (32 - prefix) };
            assert_eq!(ip & mask, ip, "non-canonical network address in ru_ipv4.bin");
            let end = ip | !mask;
            if let Some(last_end) = prev_end {
                assert!(ip > last_end, "ru_ipv4.bin is unsorted or overlapping");
            }
            prev_end = Some(end);
        }
    }

    #[test]
    fn ru_ipv4_table_matches_key_russian_hosts_and_excludes_foreign_and_private() {
        for (label, ip) in [
            ("reg.ru", "194.67.72.31"),
            ("showcase-static.reg.ru", "194.67.72.36"),
            ("img.reg.ru", "194.58.116.35"),
            ("api.flocktory.com (Yandex Cloud)", "158.160.126.5"),
            ("ya.ru", "77.88.55.242"),
            ("yastatic.net", "37.9.64.225"),
            ("api.ekacvda.com (VK)", "89.208.216.86"),
            ("www.artfut.com (Selectel)", "90.156.156.112"),
            ("cdn.wavesend.ru", "82.147.67.102"),
        ] {
            let addr: Ipv4Addr = ip.parse().unwrap();
            assert!(contains_ipv4(addr), "expected {label} ({ip}) to be in RU table");
        }

        for (label, ip) in [
            ("Cloudflare", "1.1.1.1"),
            ("Google DNS", "8.8.8.8"),
            ("Google", "142.251.155.119"),
            ("Telegram DC2", "149.154.167.99"),
            ("Telegram DC4", "91.108.56.101"),
            ("Discord", "162.159.138.232"),
            ("GitHub", "140.82.121.3"),
            ("Finland VPN exit", "31.77.122.6"),
            ("Loopback", "127.0.0.1"),
            ("LAN", "192.168.31.1"),
            ("Private 10", "10.0.0.1"),
            ("Multicast", "224.0.0.252"),
        ] {
            let addr: Ipv4Addr = ip.parse().unwrap();
            assert!(!contains_ipv4(addr), "unexpected {label} ({ip}) in RU table");
        }
    }

    #[test]
    fn shared_domain_lists_format_cleanly_for_both_engines() {
        let xr = xray_domains();
        assert!(xr.contains(&"domain:ru".to_string()));
        assert!(xr.contains(&"domain:xn--p1ai".to_string()));
        assert!(xr.contains(&"domain:vk.com".to_string()));
        assert!(xr.contains(&"domain:flocktory.com".to_string()));

        let sb = singbox_domain_suffixes();
        assert!(sb.contains(&".ru".to_string()));
        assert!(sb.contains(&".xn--p1ai".to_string()));
        assert!(sb.contains(&".su".to_string()));
        // Multi-label domains omit the leading dot so sing-box matches both apex and subdomains.
        assert!(sb.contains(&"vk.com".to_string()));
        assert!(!sb.contains(&".vk.com".to_string()));
        assert!(sb.contains(&"flocktory.com".to_string()));
    }
}
