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
    let mut kcp = good.clone();
    kcp["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("kcp");
    let mut routes = good.clone();
    routes["routing"] = serde_json::json!({"rules":[]});
    let mut unsafe_tls = good.clone();
    unsafe_tls["outbounds"][0]["streamSettings"]["tlsSettings"]["allowInsecure"] = serde_json::json!(true);
    let mut masks = good.clone();
    masks["outbounds"][0]["streamSettings"]["finalMask"] = serde_json::json!({"tcp":[{"type":"header-dns"}]});
    let mut empty_masks = good.clone();
    empty_masks["outbounds"][0]["streamSettings"]["finalMask"] = serde_json::json!({"tcp":[]});
    let cfg = serde_json::to_string(&[chained, kcp, routes, unsafe_tls, masks, empty_masks, good]).unwrap();
    let (servers, skipped) = super::parse_body(&cfg).unwrap();
    assert_eq!((servers.len(), skipped), (1, 6));
    assert!(super::parse_body("[{invalid]").is_err());
}

#[test]
fn xray_finalmask_fragment_freedom_dialer_and_transports_translate_to_native_singbox() {
    let mut frag = happ_profile("vless");
    frag["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("raw");
    frag["outbounds"][0]["streamSettings"]["finalmask"] = serde_json::json!({
        "tcp": [{
            "type": "fragment",
            "settings": { "packets": "tlshello", "length": "6-12", "delay": "8-25", "maxSplit": "64" }
        }]
    });
    let mut rec_frag = happ_profile("trojan");
    rec_frag["outbounds"][0]["streamSettings"]["finalMask"] = serde_json::json!({
        "tcp": [{ "type": "fragment", "settings": { "packets": "1-3", "lengths": "10-20", "delays": "5-15" } }]
    });
    let mut freedom_frag = happ_profile("vless");
    freedom_frag["outbounds"][0]["streamSettings"]["sockopt"] = serde_json::json!({ "dialerProxy": "frag" });
    freedom_frag["outbounds"].as_array_mut().unwrap().push(serde_json::json!({
        "tag": "frag",
        "protocol": "freedom",
        "settings": { "fragment": { "packets": "tlshello", "length": "10-20", "interval": "10-20" } }
    }));
    let mut xhttp = happ_profile("vless");
    xhttp["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("xhttp");
    xhttp["outbounds"][0]["streamSettings"]["xhttpSettings"] = serde_json::json!({
        "path": "/xhttp", "host": "cdn.example", "mode": "auto"
    });
    let mut ws = happ_profile("trojan");
    ws["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("ws");
    ws["outbounds"][0]["streamSettings"]["wsSettings"] = serde_json::json!({
        "path": "/ws", "headers": { "Host": "ws.example" }
    });
    let mut grpc = happ_profile("vless");
    grpc["outbounds"][0]["streamSettings"]["network"] = serde_json::json!("grpc");
    grpc["outbounds"][0]["streamSettings"]["grpcSettings"] = serde_json::json!({ "serviceName": "svc" });

    let cfg = serde_json::to_string(&[frag, rec_frag, freedom_frag, xhttp, ws, grpc]).unwrap();
    let (servers, skipped) = super::parse_body(&cfg).unwrap();
    assert_eq!((servers.len(), skipped), (6, 0));

    let out_frag = crate::build_singbox_outbound(&servers[0], "proxy", "192.0.2.1");
    assert_eq!(out_frag["tls"]["fragment"], true);
    assert_eq!(out_frag["tls"]["fragment_fallback_delay"], "500ms");
    assert!(out_frag["tls"].get("record_fragment").is_none());
    assert_eq!(out_frag["tls"]["reality"]["support_x25519mlkem768"], true);

    let out_rec = crate::build_singbox_outbound(&servers[1], "proxy", "192.0.2.1");
    assert_eq!(out_rec["tls"]["fragment"], true);
    assert_eq!(out_rec["tls"]["record_fragment"], true);

    let out_freedom = crate::build_singbox_outbound(&servers[2], "proxy", "192.0.2.1");
    assert_eq!(out_freedom["tls"]["fragment"], true);

    let out_xhttp = crate::build_singbox_outbound(&servers[3], "proxy", "192.0.2.1");
    assert_eq!(out_xhttp["transport"]["type"], "xhttp");
    assert_eq!(out_xhttp["transport"]["path"], "/xhttp");
    assert_eq!(out_xhttp["transport"]["host"], "cdn.example");
    assert_eq!(out_xhttp["transport"]["mode"], "auto");

    let out_ws = crate::build_singbox_outbound(&servers[4], "proxy", "192.0.2.1");
    assert_eq!(out_ws["transport"]["type"], "ws");
    assert_eq!(out_ws["transport"]["path"], "/ws");
    assert_eq!(out_ws["transport"]["headers"]["Host"], "ws.example");

    let out_grpc = crate::build_singbox_outbound(&servers[5], "proxy", "192.0.2.1");
    assert_eq!(out_grpc["transport"]["type"], "grpc");
    assert_eq!(out_grpc["transport"]["service_name"], "svc");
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
