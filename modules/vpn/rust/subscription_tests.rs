use super::{header_text, normalize_link, redact_urls, split_placeholders};
use crate::parse_subscription;

#[test]
fn a_plain_address_passes_and_an_app_link_is_unwrapped() {
    assert_eq!(normalize_link("  https://sub.example.com/a/b?x=1 ").unwrap(), "https://sub.example.com/a/b?x=1");
    assert_eq!(normalize_link("").unwrap(), "");
    // Live, 2026-11-26: the user pasted Happ's "add" link and the fetch failed with
    // `Unknown Scheme: unknown scheme 'happ'`.
    assert_eq!(normalize_link("happ://add/https://zestful.example/AbC+d").unwrap(), "https://zestful.example/AbC+d");
    assert_eq!(normalize_link("incy://add/https://a.example/s").unwrap(), "https://a.example/s");
    assert_eq!(normalize_link("v2raytun://import/https://a.example/s#My%20VPN").unwrap(), "https://a.example/s");
    assert_eq!(normalize_link("hiddify://import/https://a.example/s").unwrap(), "https://a.example/s");
    assert_eq!(
        normalize_link("clash://install-config?url=https%3A%2F%2Fa.example%2Fs%3Ftoken%3Dx%2By&name=n").unwrap(),
        "https://a.example/s?token=x+y"
    );
    assert_eq!(
        normalize_link("sing-box://import-remote-profile?url=https%3A%2F%2Fa.example%2Fs#Name").unwrap(),
        "https://a.example/s"
    );
}

#[test]
fn a_plus_in_a_token_stays_a_plus() {
    assert_eq!(normalize_link("happ://add/https://a.example/t+k%2Bz").unwrap(), "https://a.example/t+k%2Bz");
    assert_eq!(normalize_link("clash://install-config?url=https://a.example/t+k").unwrap(), "https://a.example/t+k");
}

#[test]
fn what_cannot_be_fetched_is_refused_with_a_reason_and_without_the_link() {
    let secret = "SeCrEtToKeN";
    for link in [
        format!("happ://crypt4/{secret}"),
        format!("happ://crypt5/{secret}"),
        format!("incy://crypt1/{secret}"),
        format!("happ://add/happ://add/https://a.example/{secret}"),
        format!("https://user:{secret}@a.example/s"),
        format!("https://127.0.0.1/{secret}"),
        format!("https://localhost/{secret}"),
        format!("http://[::1]/{secret}"),
        format!("https://169.254.1.1/{secret}"),
        format!("ftp://a.example/{secret}"),
        format!("just {secret}"),
        format!("happ://add/{secret}"),
    ] {
        let error = normalize_link(&link).unwrap_err();
        assert!(!error.contains(secret), "{link}: {error}");
        assert!(!error.is_empty());
    }
    assert!(normalize_link("happ://crypt4/x").unwrap_err().contains("Зашифрованн"));
    // A home server on the local network is a real subscription source.
    assert_eq!(normalize_link("http://192.168.31.5:2096/sub/x").unwrap(), "http://192.168.31.5:2096/sub/x");
}

#[test]
fn an_error_keeps_the_host_and_drops_the_token_and_the_user() {
    let message = "subscription request failed: https://sub.example.com/api/v1/TOKEN123?client=x: Connection Failed";
    let redacted = redact_urls(message);
    assert!(!redacted.contains("TOKEN123") && !redacted.contains("client=x"), "{redacted}");
    assert!(redacted.contains("https://sub.example.com/…"), "{redacted}");
    let with_user = redact_urls("GET https://alice:pw123@sub.example.com: refused");
    assert!(!with_user.contains("alice") && !with_user.contains("pw123"), "{with_user}");
    assert!(with_user.contains("https://sub.example.com"), "{with_user}");
    assert_eq!(redact_urls("no url here"), "no url here");
    assert_eq!(redact_urls("host https://only.example.com ok"), "host https://only.example.com ok");
}

#[test]
fn a_header_in_base64_is_read_as_text() {
    assert_eq!(header_text("base64:0J/RgNC40LLQtdGC"), "Привет");
    assert_eq!(header_text("  plain title "), "plain title");
}

// Live, 2026-11-26: without a device id the provider sent three entries at 0.0.0.0 whose
// names are its message, and the picker showed them as servers.
#[test]
fn placeholders_become_comments_and_never_servers() {
    let body = "\
vless://00000000-0000-0000-0000-000000000000@0.0.0.0:1?security=none#%E2%9D%8C%20%D0%92%D0%B0%D1%88%D0%B5%20%D0%BF%D1%80%D0%B8%D0%BB%D0%BE%D0%B6%D0%B5%D0%BD%D0%B8%D0%B5\n\
vless://id@real.example:443?security=tls&sni=real.example#Real\n\
vless://11111111-2222-3333-4444-555555555555@0.0.0.0:443#Notice%20two\n\
trojan://00000000-0000-0000-0000-000000000000@x.example:443#Zero%20password";
    let (servers, skipped) = parse_subscription(body);
    assert_eq!(skipped, 0);
    let (servers, comments) = split_placeholders(servers);
    assert_eq!(servers.iter().map(|s| s.tag.as_str()).collect::<Vec<_>>(), ["Real"]);
    assert_eq!(comments, ["❌ Ваше приложение", "Notice two", "Zero password"]);
}

fn happ_profile(protocol: &str) -> serde_json::Value {
    let (settings, stream) = if protocol == "vless" {
        (serde_json::json!({"vnext":[{"address":"edge.example","port":443,
            "users":[{"id":"11111111-2222-4333-8444-555555555555","encryption":"none","flow":"xtls-rprx-vision"}]}]}),
         serde_json::json!({"network":"tcp","security":"reality","realitySettings":{
            "serverName":"front.example","fingerprint":"firefox","publicKey":"fixtureKey","shortId":"aabb"}}))
    } else {
        (serde_json::json!({"servers":[{"address":"edge.example","port":443,"password":"fixture-password"}]}),
         serde_json::json!({"network":"raw","security":"tls","tlsSettings":{"serverName":"front.example","alpn":["h2"]}}))
    };
    serde_json::json!({
        "remarks":"Example node",
        "meta":{"serverDescription":"Example group"},
        "log":{"loglevel":"warning"},
        "inbounds":[{"listen":"127.0.0.1","protocol":"socks","tag":"socks","port":10808,"settings":{"udp":true}}],
        "outbounds":[{"tag":"proxy","protocol":protocol,"settings":settings,"streamSettings":stream}]
    })
}

#[test]
fn happ_xray_object_array_and_base64_keep_supported_servers() {
    use base64::Engine;
    let vless = happ_profile("vless");
    let trojan = happ_profile("trojan");
    let (servers, skipped) = super::parse_body(&vless.to_string()).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(servers[0].sni, "front.example");
    assert_eq!(servers[0].fp, "firefox");
    assert_eq!(servers[0].pbk, "fixtureKey");
    assert_eq!(servers[0].sid, "aabb");
    assert_eq!(servers[0].flow, "xtls-rprx-vision");
    let body = serde_json::to_string_pretty(&[vless, trojan]).unwrap();
    for body in [format!("\u{feff}{body}"), base64::engine::general_purpose::STANDARD.encode(body)] {
        let (servers, skipped) = super::parse_body(&body).unwrap();
        assert_eq!((servers.len(), skipped), (2, 0));
        assert_eq!(servers[1].uuid, "fixture-password");
        let dial = crate::build_singbox_outbound(&servers[1], "proxy", "192.0.2.1");
        assert_eq!(dial["tls"]["insecure"], false);
        assert_eq!(dial["tls"]["alpn"], serde_json::json!(["h2"]));
        assert!(dial["tls"].get("utls").is_none());
    }
}

#[test]
fn incompatible_xray_transport_and_policy_never_import_as_a_simpler_tunnel() {
    let good = happ_profile("trojan");
    let mut chained = good.clone();
    chained["outbounds"][0]["streamSettings"]["sockopt"] = serde_json::json!({"dialerProxy":"side"});
    let mut xhttp = good.clone();
    xhttp["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("xhttp");
    let mut routes = good.clone();
    routes["routing"] = serde_json::json!({"rules":[]});
    let mut unsafe_tls = good.clone();
    unsafe_tls["outbounds"][0]["streamSettings"]["tlsSettings"]["allowInsecure"] = serde_json::json!(true);
    let mut masks = good.clone();
    masks["outbounds"][0]["streamSettings"]["finalMask"] = serde_json::json!({"tcp":[]});
    let cfg = serde_json::to_string(&[chained, xhttp, routes, unsafe_tls, masks, good]).unwrap();
    let (servers, skipped) = super::parse_body(&cfg).unwrap();
    assert_eq!((servers.len(), skipped), (1, 5));
    assert!(super::parse_body("[{invalid]").is_err());
}

#[test]
fn legacy_plain_and_unpadded_base64_verify_tls_by_default_and_honor_explicit_opt_in() {
    use base64::Engine;
    let line = "vless://id@edge.example:443?security=tls#example";
    for candidate in [line.to_string(), base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(line)] {
        let (servers, skipped) = super::parse_body(&candidate).unwrap();
        assert_eq!((servers.len(), skipped), (1, 0));
        let outbound = crate::build_singbox_outbound(&servers[0], "proxy", "192.0.2.1");
        assert_eq!(outbound["tls"]["insecure"], false);
        assert_eq!(outbound["tls"]["alpn"], serde_json::json!(["h2", "http/1.1"]));
    }

    let body = "\
vless://id@edge.example:443?security=tls&allowInsecure=1#vless-opt-in\n\
trojan://pass@edge.example:443?security=tls#trojan-default\n\
trojan://pass@edge.example:443?security=tls&insecure=true#trojan-opt-in";
    let (servers, skipped) = super::parse_body(body).unwrap();
    assert_eq!((servers.len(), skipped), (3, 0));
    assert_eq!(crate::build_singbox_outbound(&servers[0], "proxy", "192.0.2.1")["tls"]["insecure"], true);
    assert_eq!(crate::build_singbox_outbound(&servers[1], "proxy", "192.0.2.1")["tls"]["insecure"], false);
    assert_eq!(crate::build_singbox_outbound(&servers[2], "proxy", "192.0.2.1")["tls"]["insecure"], true);
}

#[test]
fn current_libxray_flat_vless_and_renamed_reality_key_are_preserved() {
    let mut profile = happ_profile("vless");
    profile["outbounds"][0]["settings"] = serde_json::json!({
        "address":"edge.example","port":443,"id":"11111111-2222-4333-8444-555555555555",
        "encryption":"none","flow":"xtls-rprx-vision"});
    profile["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("raw");
    let cfg = &mut profile["outbounds"][0]["streamSettings"]["realitySettings"];
    cfg.as_object_mut().unwrap().remove("publicKey");
    cfg["password"] = serde_json::json!("currentKey");
    let (servers, skipped) = super::parse_body(&profile.to_string()).unwrap();
    assert_eq!((servers.len(), skipped), (1, 0));
    let out = crate::build_singbox_outbound(&servers[0], "proxy", "192.0.2.1");
    assert_eq!(out["tls"]["reality"]["public_key"], "currentKey");
    profile["outbounds"][0]["streamSettings"]["realitySettings"]["publicKey"] = serde_json::json!("differentKey");
    let (servers, skipped) = super::parse_body(&profile.to_string()).unwrap();
    assert_eq!((servers.len(), skipped), (0, 1));
}
