//! Native Xray for profiles that cannot be losslessly represented by sing-box.
//! Only outbound data is accepted from a subscription. An elevated launch rebuilds
//! the entire configuration, rechecking it even if the cache or plan was edited.
use super::{ru_routing, VpnServer, CREATE_NO_WINDOW, SOCKS_PORT, TUN_NAME};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PLAN: &str = "unidtk-xray-v2";
const MAX_PROFILE: usize = 256 * 1024;
const INVALID: &str = "Unsupported or unsafe native Xray profile";
const CORE_SHA256: &str = "1ca7a2cf61ba2c5d20b21a80d405b57933939751081cb289f07bd8ddf7cc3185";

fn keys(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
}

fn field(value: &Value, key: &str, allowed: &[&str]) -> bool {
    value.get(key).is_none_or(|v| keys(v, allowed))
}

fn text(v: &Value) -> Option<&str> {
    v.as_str()
        .filter(|s| !s.is_empty() && s.len() <= 2048 && !s.chars().any(char::is_control))
}

fn endpoint(ob: &Value) -> Option<(&str, u16)> {
    let settings = &ob["settings"];
    let ep = match text(&ob["protocol"])? {
        "trojan" => {
            if !keys(settings, &["servers"]) || settings["servers"].as_array()?.len() != 1 {
                return None;
            }
            let ep = &settings["servers"][0];
            if !keys(ep, &["address", "port", "password", "level"]) {
                return None;
            }
            text(&ep["password"])?;
            ep
        }
        "vless" => {
            let (ep, user) = if keys(settings, &["vnext"]) {
                if settings["vnext"].as_array()?.len() != 1 {
                    return None;
                }
                let ep = &settings["vnext"][0];
                if !keys(ep, &["address", "port", "users"]) || ep["users"].as_array()?.len() != 1 {
                    return None;
                }
                (ep, &ep["users"][0])
            } else {
                (settings, settings)
            };
            if !keys(
                user,
                &["address", "port", "id", "flow", "encryption", "level"],
            ) || !matches!(user["encryption"].as_str(), None | Some("none"))
                || !matches!(user["flow"].as_str(), None | Some("" | "xtls-rprx-vision"))
                || text(&user["id"])?.chars().all(|c| matches!(c, '0' | '-'))
            {
                return None;
            }
            ep
        }
        "hysteria" => {
            if !keys(settings, &["address", "port", "version"]) || settings["version"] != 2 {
                return None;
            }
            settings
        }
        _ => return None,
    };
    let host = text(&ep["address"])?;
    let port = u16::try_from(ep["port"].as_u64()?).ok()?;
    if host.len() > 253
        || host
            .chars()
            .any(|c| !c.is_ascii_alphanumeric() && !".-:[]".contains(c))
        || port < 2
        || matches!(host, "0.0.0.0" | "::" | "[::]")
    {
        return None;
    }
    Some((host, port))
}

fn valid_fragment(value: &Value) -> bool {
    keys(
        value,
        &[
            "interval", "length", "packets", "delay", "delays", "lengths", "maxSplit",
        ],
    ) && value.get("packets").is_some()
}

fn valid_stream(s: &Value, proto: &str) -> bool {
    if !keys(
        s,
        &[
            "network",
            "security",
            "tcpSettings",
            "rawSettings",
            "tlsSettings",
            "realitySettings",
            "grpcSettings",
            "wsSettings",
            "xhttpSettings",
            "hysteriaSettings",
            "sockopt",
            "finalmask",
            "finalMask",
        ],
    ) || !field(s, "tcpSettings", &[])
        || !field(s, "rawSettings", &[])
    {
        return false;
    }
    match s["security"].as_str() {
        Some("tls") if s.get("realitySettings").is_none() => {
            let t = &s["tlsSettings"];
            if !keys(
                t,
                &[
                    "alpn",
                    "serverName",
                    "fingerprint",
                    "pinnedPeerCertSha256",
                    "allowInsecure",
                ],
            ) || t.get("allowInsecure").is_some_and(|v| v != false)
            {
                return false;
            }
        }
        Some("reality") if s.get("tlsSettings").is_none() => {
            let r = &s["realitySettings"];
            if !keys(
                r,
                &[
                    "serverName",
                    "fingerprint",
                    "publicKey",
                    "password",
                    "shortId",
                    "spiderX",
                    "show",
                ],
            ) || text(&r["fingerprint"]).is_none()
                || text(&r["serverName"]).is_none()
                || r.get("show").is_some_and(|v| v != false)
                || (r.get("publicKey").is_some()
                    && r.get("password").is_some()
                    && r["publicKey"] != r["password"])
                || text(&r["publicKey"])
                    .or_else(|| text(&r["password"]))
                    .is_none()
            {
                return false;
            }
        }
        _ => return false,
    }
    let network = s["network"].as_str().unwrap_or("tcp");
    if (proto == "hysteria") != (network == "hysteria") {
        return false;
    }
    match network {
        "tcp" | "raw" => {}
        "ws" if keys(&s["wsSettings"], &["path", "host", "headers"]) => {}
        "grpc"
            if field(
                s,
                "grpcSettings",
                &[
                    "serviceName",
                    "multiMode",
                    "authority",
                    "idle_timeout",
                    "health_check_timeout",
                    "permit_without_stream",
                    "initial_windows_size",
                ],
            ) => {}
        "xhttp" if keys(&s["xhttpSettings"], &["extra", "host", "mode", "path"]) => {
            if !field(
                &s["xhttpSettings"],
                "extra",
                &[
                    "mode",
                    "headers",
                    "scMaxBufferedPosts",
                    "scMaxEachPostBytes",
                    "scMinPostsIntervalMs",
                    "seqKey",
                    "seqPlacement",
                    "serverMaxHeaderBytes",
                    "sessionIDKey",
                    "sessionIDPlacement",
                    "sessionKey",
                    "sessionPlacement",
                    "uplinkDataKey",
                    "uplinkDataPlacement",
                    "uplinkHTTPMethod",
                    "xPaddingBytes",
                    "xPaddingKey",
                    "xPaddingMethod",
                    "xPaddingObfsMode",
                    "xPaddingPlacement",
                    "xmux",
                ],
            ) {
                return false;
            }
        }
        "hysteria"
            if keys(&s["hysteriaSettings"], &["auth", "version"])
                && s["hysteriaSettings"]["version"] == 2
                && text(&s["hysteriaSettings"]["auth"]).is_some()
                && s["security"] == "tls" => {}
        _ => return false,
    }
    if s.get("finalmask").is_some() && s.get("finalMask").is_some() {
        return false;
    }
    if let Some(mask) = s.get("finalmask").or_else(|| s.get("finalMask")) {
        if !keys(mask, &["tcp"])
            || !mask["tcp"].as_array().is_some_and(|a| {
                (1..=8).contains(&a.len())
                    && a.iter().all(|x| {
                        keys(x, &["settings", "type"])
                            && x["type"] == "fragment"
                            && valid_fragment(&x["settings"])
                    })
            })
        {
            return false;
        }
    }
    if let Some(opt) = s.get("sockopt") {
        if !valid_sockopt(opt, true) {
            return false;
        }
    }
    true
}

// A fragmenting Freedom dialer may carry the same TCP tuning as the main
// transport. Only the main outbound may select a dialer: no auxiliary chains,
// interface selection, marks or arbitrary OS socket options.
fn valid_sockopt(opt: &Value, primary: bool) -> bool {
    if !keys(
        opt,
        &[
            "dialerProxy",
            "domainStrategy",
            "tcpKeepAliveIdle",
            "tcpKeepAliveInterval",
            "tcpUserTimeout",
            "customSockopt",
        ],
    ) {
        return false;
    }
    if !primary
        && (opt.get("dialerProxy").is_some()
            || ["tcpKeepAliveIdle", "tcpKeepAliveInterval", "tcpUserTimeout"]
                .iter()
                .any(|k| {
                    opt.get(*k)
                        .is_some_and(|v| !v.as_u64().is_some_and(|n| n <= i32::MAX as u64))
                }))
    {
        return false;
    }
    if let Some(custom) = opt.get("customSockopt") {
        if !custom.as_array().is_some_and(|a| {
            a.len() <= 1
                && a.iter().all(|v| {
                    keys(v, &["opt", "type", "value"])
                        && v["type"] == "int"
                        && (v["opt"] == "1" || v["opt"] == 1)
                        && (v["value"] == "1" || v["value"] == 1)
                })
        }) {
            return false;
        }
    }
    true
}

fn valid_aux(ob: &Value, is_dialer: bool) -> bool {
    match ob["protocol"].as_str() {
        Some("freedom") => {
            if let Some(settings) = ob.get("settings") {
                if !keys(settings, &["fragment"]) || !valid_fragment(&settings["fragment"]) {
                    return false;
                }
            }
            let stream = &ob["streamSettings"];
            field(ob, "streamSettings", &["sockopt"])
                && if is_dialer && ob.get("settings").is_some() {
                    stream
                        .get("sockopt")
                        .is_none_or(|v| valid_sockopt(v, false))
                } else {
                    field(stream, "sockopt", &["domainStrategy"])
                }
        }
        Some("dns" | "blackhole") => {
            ob.get("settings").is_none() && ob.get("streamSettings").is_none()
        }
        _ => false,
    }
}

fn valid_graph(p: &Value) -> bool {
    let Some(a) = p["outbounds"].as_array() else {
        return false;
    };
    if a.is_empty() || a.len() > 16 || endpoint(&a[0]).is_none() {
        return false;
    }
    let dialer = a[0]["streamSettings"]["sockopt"].get("dialerProxy");
    let mut tags = HashSet::new();
    for (i, ob) in a.iter().enumerate() {
        let Some(tag) = text(&ob["tag"]) else {
            return false;
        };
        if !tags.insert(tag) || !keys(ob, &["protocol", "tag", "settings", "streamSettings"]) {
            return false;
        }
        if i == 0 {
            if !valid_stream(
                &ob["streamSettings"],
                ob["protocol"].as_str().unwrap_or_default(),
            ) {
                return false;
            }
        } else if !valid_aux(ob, dialer == Some(&ob["tag"])) {
            return false;
        }
    }
    if let Some(dialer) = dialer {
        if !a[1..]
            .iter()
            .any(|o| &o["tag"] == dialer && o["protocol"] == "freedom")
        {
            return false;
        }
    }
    if let Some(dns) = p.get("dns") {
        if !keys(dns, &["tag", "queryStrategy", "servers"])
            || !dns["servers"].as_array().is_some_and(|a| {
                (1..=16).contains(&a.len())
                    && a.iter()
                        .all(|d| text(d).is_some_and(|s| s.parse::<std::net::IpAddr>().is_ok()))
            })
        {
            return false;
        }
    }
    if let Some(routing) = p.get("routing") {
        if !keys(routing, &["domainMatcher", "domainStrategy", "rules"]) {
            return false;
        }
        let Some(rules) = routing["rules"].as_array() else {
            return false;
        };
        if rules.is_empty() || rules.len() > 256 {
            return false;
        }
        for r in rules {
            if !keys(
                r,
                &[
                    "type",
                    "outboundTag",
                    "domain",
                    "ip",
                    "network",
                    "port",
                    "protocol",
                    "inboundTag",
                ],
            ) || r["type"] != "field"
                || !text(&r["outboundTag"]).is_some_and(|k| tags.contains(k))
            {
                return false;
            }
            if let Some(ids) = r.get("inboundTag") {
                if !ids.as_array().is_some_and(|a| {
                    !a.is_empty() && a.iter().all(|id| id.is_string() && id == &p["dns"]["tag"])
                }) {
                    return false;
                }
            }
            for field in ["domain", "ip"] {
                if let Some(v) = r.get(field) {
                    if !v.as_array().is_some_and(|a| {
                        a.iter().all(|q| {
                            text(q).is_some_and(|s| {
                                let s = s.to_ascii_lowercase();
                                !s.starts_with("ext:")
                                    && !s.starts_with("ext-")
                                    && !s.starts_with("geoip:")
                                    && !s.starts_with("geosite:")
                            })
                        })
                    }) {
                        return false;
                    }
                }
            }
        }
    }
    a.len() == 1 || p.get("routing").is_some()
}

/// A private cache record, never the public ServerView. Logs, arbitrary listeners,
/// API/stats endpoints, files and provider UI metadata cannot reach a child.
fn profile(p: &Value) -> Option<Value> {
    if !keys(
        p,
        &[
            "remarks",
            "meta",
            "log",
            "inbounds",
            "outbounds",
            "dns",
            "routing",
        ],
    ) || !valid_graph(p)
        || serde_json::to_vec(p).ok()?.len() > MAX_PROFILE
    {
        return None;
    }
    if let Some(inbounds) = p.get("inbounds") {
        if !inbounds.as_array()?.iter().all(|i| {
            matches!(i["listen"].as_str(), Some("127.0.0.1" | "::1"))
                && matches!(i["protocol"].as_str(), Some("socks" | "http"))
        }) {
            return None;
        }
    }
    let mut out = json!({"outbounds":p["outbounds"]});
    for k in ["dns", "routing"] {
        if let Some(v) = p.get(k) {
            out[k] = v.clone();
        }
    }
    Some(out)
}

pub(crate) fn import(p: &Value) -> Option<VpnServer> {
    let canonical = profile(p)?;
    let ob = &p["outbounds"][0];
    let (host, port) = endpoint(ob)?;
    let s = &ob["streamSettings"];
    let tag: String = p["remarks"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    Some(VpnServer {
        tag: if tag.is_empty() {
            format!("{host}:{port}")
        } else {
            tag
        },
        protocol: text(&ob["protocol"])?.into(),
        host: host.into(),
        port,
        network: s["network"].as_str().unwrap_or("tcp").into(),
        security: text(&s["security"])?.into(),
        uuid: String::new(),
        sni: String::new(),
        fp: String::new(),
        pbk: String::new(),
        sid: String::new(),
        flow: String::new(),
        path: String::new(),
        service_name: String::new(),
        key: String::new(),
        group: String::new(),
        tls_insecure: false,
        tls_alpn: None,
        xray: Some(canonical),
    })
}

pub(crate) fn plan(p: &Value, tun: &str, dial: &str) -> Value {
    json!({"engine": PLAN,"profile":p,"tun":tun,"dial":dial})
}

fn valid_dial_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let ip = raw.trim().parse::<Ipv4Addr>().ok()?;
    if ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_link_local()
    {
        return None;
    }
    Some(ip)
}

fn apply_dial(ob: &mut Value, dial: &str) -> Result<(), String> {
    let proto = text(&ob["protocol"]).ok_or(INVALID)?.to_string();
    let orig_host = {
        let settings = &mut ob["settings"];
        let addr_slot = match proto.as_str() {
            "trojan" => &mut settings["servers"][0]["address"],
            "vless" if settings.get("vnext").is_some() => &mut settings["vnext"][0]["address"],
            "vless" | "hysteria" => &mut settings["address"],
            _ => return Err(INVALID.into()),
        };
        let orig = text(addr_slot).ok_or(INVALID)?.to_string();
        *addr_slot = json!(dial);
        orig
    };

    // Preserve the original hostname for TLS SNI and HTTP Host headers when the
    // subscription omitted them and relied implicitly on `address`.
    if orig_host.parse::<IpAddr>().is_err() {
        let stream = &mut ob["streamSettings"];
        if stream["security"].as_str() == Some("tls") {
            let needs_sni = stream
                .get("tlsSettings")
                .and_then(|t| t.get("serverName"))
                .and_then(Value::as_str)
                .map_or(true, |s| s.trim().is_empty());
            if needs_sni {
                if !stream["tlsSettings"].is_object() {
                    stream["tlsSettings"] = json!({});
                }
                stream["tlsSettings"]["serverName"] = json!(orig_host);
            }
        }
        match stream["network"].as_str() {
            Some("ws") => {
                if let Some(ws) = stream.get_mut("wsSettings").and_then(Value::as_object_mut) {
                    let has_host = ws
                        .get("host")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    let has_header_host = ws
                        .get("headers")
                        .and_then(Value::as_object)
                        .is_some_and(|h| {
                            h.iter().any(|(k, v)| {
                                k.eq_ignore_ascii_case("host")
                                    && v.as_str().is_some_and(|s| !s.trim().is_empty())
                            })
                        });
                    if !has_host && !has_header_host {
                        ws.insert("host".into(), json!(orig_host));
                    }
                }
            }
            Some("xhttp") => {
                if let Some(xh) = stream.get_mut("xhttpSettings").and_then(Value::as_object_mut) {
                    let has_host = xh
                        .get("host")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    if !has_host {
                        xh.insert("host".into(), json!(orig_host));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn socks(port: u16, tag: &str) -> Value {
    json!({"listen":"127.0.0.1","port":port,"protocol":"socks","tag":tag,
        "settings":{"auth":"noauth","udp":true},
        "sniffing":{"enabled":true,"destOverride":["http","tls","quic"],"routeOnly":true}})
}

fn render(p: &Value, port: u16, tun: Option<&str>, dial: Option<&str>) -> Result<Value, String> {
    let mut c = profile(p).ok_or(INVALID)?;
    if let Some(dial_ip) = dial {
        let valid = valid_dial_ipv4(dial_ip).ok_or(INVALID)?;
        apply_dial(&mut c["outbounds"][0], &valid.to_string())?;
    }
    // Never trust log paths from a subscription; the elevated helper owns the
    // log destination and opens it via `Stdio` after `safe_dir` verification.
    // Disable per-connection access logs (`"access": "none"`) so browsing does
    // not churn `singbox.log` while warnings and errors remain recorded.
    c["log"] = json!({
        "loglevel": if tun.is_some() { "warning" } else { "none" },
        "access": "none"
    });
    let mut inbound = vec![socks(port, "unidtk-socks")];
    if let Some(cidr) = tun {
        let ip = cidr
            .strip_suffix("/30")
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .ok_or(INVALID)?;
        if !ip.is_private() || ip.octets()[3] % 4 != 1 {
            return Err(INVALID.into());
        }
        let tun_dns = c["dns"]
            .get("servers")
            .cloned()
            .unwrap_or_else(|| json!([ru_routing::PROXY_DNS_PRIMARY, ru_routing::PROXY_DNS_SECONDARY]));
        // IPv4-only TUN route (`0.0.0.0/0`): omitting `::/0` lets Xray's
        // `misconfigtun` WFP filter block IPv6 cleanly instead of blackholing
        // Happy Eyeballs sockets on an IPv4-only adapter.
        inbound.push(json!({"protocol":"tun","tag":"unidtk-tun",
            "settings":{"name":TUN_NAME,"gateway":[cidr],"mtu":1280,"dns":tun_dns,
                "autoSystemRoutingTable":["0.0.0.0/0"],"autoOutboundsInterface":"auto",
                "autoSystemWfpBlockLeak":["dns","misconfigtun"]},
            "sniffing":{"enabled":true,"destOverride":["http","tls","quic"],"routeOnly":true}
        }));
        // A provider's own routing graph wins. For a single outbound install the
        // full application policy: split TCP DNS (direct domestic for RU with
        // skipFallback so foreign queries never leak, TCP over proxy for global),
        // LAN/RU domain + RIPE RU IPv4 direct bypass, multicast drop, and QUIC
        // UDP/443 block on TCP-based proxies (preserving native UDP on Hysteria 2).
        if c.get("routing").is_none() {
            let proxy_tag = text(&c["outbounds"][0]["tag"]).ok_or(INVALID)?.to_string();
            let proxy_proto = text(&c["outbounds"][0]["protocol"]).ok_or(INVALID)?.to_string();
            if matches!(
                proxy_tag.as_str(),
                "unidtk-direct" | "unidtk-dns-out" | "unidtk-block"
            ) {
                return Err(INVALID.into());
            }
            let ru_domains = ru_routing::xray_domains();
            let injected_dns = c.get("dns").is_none();
            if injected_dns {
                c["dns"] = json!({
                    "tag": "unidtk-dns-in",
                    "queryStrategy": "UseIPv4",
                    "servers": [
                        {
                            "address": format!("tcp+local://{}", ru_routing::RU_DNS_PRIMARY),
                            "port": 53,
                            "domains": ru_domains,
                            "skipFallback": true
                        },
                        {
                            "address": format!("tcp+local://{}", ru_routing::RU_DNS_SECONDARY),
                            "port": 53,
                            "domains": ru_domains,
                            "skipFallback": true
                        },
                        {
                            "address": format!("tcp://{}", ru_routing::PROXY_DNS_PRIMARY),
                            "port": 53
                        },
                        {
                            "address": format!("tcp://{}", ru_routing::PROXY_DNS_SECONDARY),
                            "port": 53
                        }
                    ]
                });
            }
            let outbounds = c["outbounds"].as_array_mut().ok_or(INVALID)?;
            outbounds.push(json!({"tag":"unidtk-direct","protocol":"freedom"}));
            outbounds.push(json!({"tag":"unidtk-dns-out","protocol":"dns"}));
            outbounds.push(json!({"tag":"unidtk-block","protocol":"blackhole"}));

            let mut rules = vec![
                json!({"type":"field","inboundTag":["unidtk-tun"],"port":"53","outboundTag":"unidtk-dns-out"}),
            ];
            if injected_dns {
                rules.push(json!({"type":"field","inboundTag":["unidtk-dns-in"],"outboundTag":proxy_tag}));
            }
            // Drop Windows local multicast/broadcast noise (LLMNR, mDNS, SSDP) instead of tunneling it.
            rules.push(json!({
                "type":"field",
                "ip":["224.0.0.0/4","255.255.255.255/32","ff00::/8"],
                "outboundTag":"unidtk-block"
            }));
            // Keep loopback, LAN, link-local and CGNAT traffic direct.
            rules.push(json!({
                "type":"field",
                "ip":["127.0.0.0/8","::1/128","10.0.0.0/8","172.16.0.0/12","192.168.0.0/16","169.254.0.0/16","100.64.0.0/10","fc00::/7","fe80::/10"],
                "outboundTag":"unidtk-direct"
            }));
            // Keep Russian domains and RIPE Russian IPv4 subnets direct so foreign
            // exit servers that drop RU destinations never hang Russian sites or their CDNs.
            rules.push(json!({
                "type":"field",
                "domain":ru_domains,
                "outboundTag":"unidtk-direct"
            }));
            rules.push(json!({
                "type":"field",
                "ip":ru_routing::ipv4_cidrs(),
                "outboundTag":"unidtk-direct"
            }));
            // XTLS Vision hard-rejects UDP/443 QUIC and TCP-based proxies stall HTTP/3;
            // blocking UDP/443 forces instant HTTP/2 fallback in Chrome while leaving
            // Hysteria 2 (native UDP) and other UDP ports (Discord voice/games) intact.
            if proxy_proto != "hysteria" {
                rules.push(json!({
                    "type":"field",
                    "network":"udp",
                    "port":"443",
                    "outboundTag":"unidtk-block"
                }));
            }
            c["routing"] = json!({
                "domainStrategy": "IPIfNonMatch",
                "rules": rules
            });
        }
    }
    c["inbounds"] = Value::Array(inbound);
    Ok(c)
}

pub(crate) fn matches_boot_plan(server: &VpnServer, saved: &Value) -> bool {
    match server.xray.as_ref() {
        Some(profile) => {
            saved.get("profile") == Some(profile) && matches!(helper_config(saved), Ok(Some(_)))
        }
        None => saved.get("engine").is_none() && saved["outbounds"].is_array(),
    }
}

pub fn helper_config(plan: &Value) -> Result<Option<Value>, String> {
    if plan.get("engine").is_none() {
        return Ok(None);
    }
    if !keys(plan, &["engine", "profile", "tun", "dial"]) || plan["engine"] != PLAN {
        return Err(INVALID.into());
    }
    let dial = text(&plan["dial"]).ok_or(INVALID)?;
    valid_dial_ipv4(dial).ok_or(INVALID)?;
    render(
        &plan["profile"],
        SOCKS_PORT,
        Some(text(&plan["tun"]).ok_or(INVALID)?),
        Some(dial),
    )
    .map(Some)
}

fn check_image(exe: &Path) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(exe).map_err(|_| "Bundled Xray core missing")?;
    let mut hash = Sha256::new();
    std::io::copy(&mut f, &mut hash).map_err(|_| "Could not verify bundled Xray")?;
    if format!("{:x}", hash.finalize()) != CORE_SHA256 {
        return Err("Bundled Xray checksum mismatch".into());
    }
    Ok(())
}

fn execute(
    exe: &Path,
    c: &Value,
    flags: u32,
    test: bool,
    log_path: Option<&Path>,
) -> Result<Child, String> {
    let mut command = Command::new(exe);
    command.arg("run");
    if test {
        command.arg("-test");
    }
    let (stdout_io, stderr_io) = match log_path.and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
    }) {
        Some(file) => {
            let err_io = file
                .try_clone()
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            (Stdio::from(file), err_io)
        }
        None => (Stdio::null(), Stdio::null()),
    };
    let mut child = command
        .args(["-format", "json", "-c", "stdin:"])
        .current_dir(exe.parent().ok_or(INVALID)?)
        .env_remove("XRAY_LOCATION_ASSET")
        .env_remove("XRAY_LOCATION_CONFIG")
        .env_remove("XRAY_CONF_DIR")
        .env_remove("XRAY_TUN_FD")
        .stdin(Stdio::piped())
        .stdout(stdout_io)
        .stderr(stderr_io)
        .creation_flags(flags)
        .spawn()
        .map_err(|_| "Xray process could not start")?;
    let sent = child.stdin.take().is_some_and(|mut stdin| {
        serde_json::to_writer(&mut stdin, c).is_ok() && stdin.flush().is_ok()
    });
    if !sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Xray config pipe closed".into());
    }
    Ok(child)
}

/// No user-selected executable, file path, raw config, startup command or log
/// location is accepted by the elevated helper. stdin closes before child reuse.
pub fn start_plan(plan: &Value, flags: u32) -> Result<Child, String> {
    start_plan_with_log(plan, flags, None)
}

/// Elevated helper entry point that routes Xray stdout/stderr to a helper-owned
/// rotated log file (never a profile-supplied path).
pub fn start_plan_with_log(
    plan: &Value,
    flags: u32,
    log_path: Option<&Path>,
) -> Result<Child, String> {
    let c = helper_config(plan)?.ok_or(INVALID)?;
    let exe = unidtk_api::paths::xray_exe();
    check_image(&exe)?;
    execute(&exe, &c, flags, false, log_path)
}

fn test_config(exe: &Path, c: &Value) -> Result<(), String> {
    let mut child = execute(exe, c, CREATE_NO_WINDOW, true, None)?;
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => return Ok(()),
            Ok(Some(_)) => return Err("Xray rejected the profile; no tunnel was started".into()),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(12)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Xray configuration check timed out".into());
            }
        }
    }
}

pub(crate) fn preflight(p: &Value) -> Result<(), String> {
    let exe = unidtk_api::paths::xray_exe();
    check_image(&exe)?;
    test_config(
        &exe,
        &render(p, SOCKS_PORT, Some("172.19.0.1/30"), Some("192.0.2.1"))?,
    )
}

pub(crate) struct ProbeChildren(Vec<Child>);
impl Drop for ProbeChildren {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn probe_configs(
    servers: &[VpnServer],
    base: u16,
    dials: &HashMap<String, Result<String, String>>,
) -> Result<Vec<Value>, String> {
    let mut configs = Vec::new();
    let mut ins = Vec::new();
    let mut outs = Vec::new();
    let mut rules = Vec::new();
    for (i, s) in servers.iter().enumerate() {
        let Some(p) = &s.xray else {
            continue;
        };
        let port = base
            .checked_add(u16::try_from(i).map_err(|_| INVALID)?)
            .ok_or(INVALID)?;
        let dial = dials
            .get(&s.host)
            .and_then(|r| r.as_ref().ok())
            .map(String::as_str);
        let c = render(p, port, None, dial)?;
        if c.get("routing").is_some()
            || c.get("dns").is_some()
            || c["outbounds"].as_array().map(Vec::len) != Some(1)
        {
            // Different DNS/routing graphs cannot share a process. Bound the
            // number of cores started by one untrusted feed.
            if configs.len() >= 8 {
                return Err("Too many independent Xray graphs for a single probe batch".into());
            }
            configs.push(c);
        } else {
            let from = format!("check-in-{i}");
            let to = format!("check-out-{i}");
            let mut out = c["outbounds"][0].clone();
            out["tag"] = json!(to);
            ins.push(socks(port, &from));
            outs.push(out);
            rules.push(json!({"type":"field","inboundTag":[from],"outboundTag":to}));
        }
    }
    if !ins.is_empty() {
        configs.push(json!({"log":{"loglevel":"none"},"inbounds":ins,"outbounds":outs,"routing":{"rules":rules}}));
    }
    Ok(configs)
}

pub(crate) fn start_probes(
    servers: &[VpnServer],
    base: u16,
    dials: &HashMap<String, Result<String, String>>,
) -> Result<ProbeChildren, String> {
    let configs = probe_configs(servers, base, dials)?;
    let mut guard = ProbeChildren(Vec::new());
    if configs.is_empty() {
        return Ok(guard);
    }
    let exe = unidtk_api::paths::xray_exe();
    check_image(&exe)?;
    for cfg in configs {
        let child = execute(&exe, &cfg, CREATE_NO_WINDOW, false, None)?;
        super::dies_with_kernel(&child);
        guard.0.push(child);
    }
    let until = Instant::now() + Duration::from_secs(5);
    while guard
        .0
        .iter_mut()
        .all(|child| matches!(child.try_wait(), Ok(None)))
    {
        if servers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.xray.is_some())
            .all(|(i, _)| super::port_is_open(base + i as u16))
        {
            return Ok(guard);
        }
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    Err("Xray probe inbounds failed to start".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::{TcpListener, TcpStream},
        path::PathBuf,
    };
    fn core() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../opt/singbox/unidtk-xray-core.exe")
            .canonicalize()
            .unwrap()
    }
    fn hysteria() -> Value {
        json!({"remarks":"fixture","outbounds":[{"protocol":"hysteria","tag":"proxy",
          "settings":{"address":"test.invalid","port":443,"version":2},
          "streamSettings":{"network":"hysteria","security":"tls","tlsSettings":{"alpn":["h3"],"serverName":"test.invalid"},
             "hysteriaSettings":{"version":2,"auth":"fixture-password"}}}]})
    }
    fn graph() -> Value {
        json!({"remarks":"chain","outbounds":[
            {"protocol":"trojan","tag":"main","settings":{"servers":[{"address":"test.invalid","port":443,"password":"secret"}]},
             "streamSettings":{"security":"tls","tlsSettings":{"serverName":"test.invalid"},
               "sockopt":{"dialerProxy":"side","domainStrategy":"UseIP"}}},
            {"tag":"side","protocol":"freedom","settings":{"fragment":{"packets":"tlshello","length":"100-200","interval":"10-20"}}},
            {"tag":"direct","protocol":"freedom"},{"tag":"drop","protocol":"blackhole"},{"tag":"dns-out","protocol":"dns"}],
            "dns":{"tag":"dns-in","servers":["1.1.1.1"],"queryStrategy":"UseIPv4"},
            "routing":{"domainStrategy":"AsIs","rules":[{"type":"field","inboundTag":["dns-in"],"outboundTag":"main"},{"type":"field","port":53,"outboundTag":"dns-out"}]}})
    }
    fn trojan_fragment_dialer() -> Value {
        let mut p = graph();
        p["outbounds"].as_array_mut().unwrap()[1..].rotate_left(1);
        let s = &mut p["outbounds"][0]["streamSettings"];
        s["network"] = json!("tcp");
        s["tcpSettings"] = json!({});
        s["finalmask"] = json!({"tcp":[
            {"type":"fragment","settings":{"packets":"tlshello","lengths":["100-200"],"delays":["1-2"],"maxSplit":"3"}},
            {"type":"fragment","settings":{"packets":"tlshello","lengths":["100-200"],"delays":["1-2"],"maxSplit":"3"}}]});
        p["outbounds"][4]["streamSettings"] = json!({"sockopt":{
            "tcpKeepAliveIdle":60,"tcpKeepAliveInterval":15,"tcpUserTimeout":30000,
            "customSockopt":[{"type":"int","opt":"1","value":"1"}]}});
        p
    }
    #[test]
    fn only_a_referenced_fragment_dialer_accepts_bounded_tcp_options() {
        let p = trojan_fragment_dialer();
        let response = via_http(serde_json::to_vec(&vec![p.clone()]).unwrap());
        assert_eq!((response.servers.len(), response.skipped), (1, 0));
        assert!(response.servers[0].xray.as_ref().unwrap()["outbounds"] == p["outbounds"]);
        for (key, bad) in [
            ("dialerProxy", json!("main")),
            ("interface", json!("eth0")),
            ("mark", json!(1)),
            ("tcpKeepAliveIdle", json!(-1)),
            ("tcpKeepAliveInterval", json!("60")),
            ("tcpUserTimeout", json!(2147483648u64)),
            (
                "customSockopt",
                json!([{"type":"int","opt":"2","value":"1"}]),
            ),
            (
                "customSockopt",
                json!([{"type":"int","opt":"1","value":"1","level":"6"}]),
            ),
        ] {
            let mut bad_graph = p.clone();
            bad_graph["outbounds"][4]["streamSettings"]["sockopt"][key] = bad;
            assert!(import(&bad_graph).is_none());
            assert!(helper_config(&plan(&bad_graph, "172.19.0.1/30", "192.0.2.1")).is_err());
        }
        let mut plain = p.clone();
        plain["outbounds"][4]
            .as_object_mut()
            .unwrap()
            .remove("settings");
        assert!(import(&plain).is_none());
        let mut unrelated = p;
        unrelated["outbounds"][0]["streamSettings"]["sockopt"]["dialerProxy"] = json!("direct");
        assert!(import(&unrelated).is_none());
    }
    #[test]
    fn native_graph_is_not_silently_flattened_or_exposed() {
        for p in [hysteria(), graph(), trojan_fragment_dialer()] {
            let server = import(&p).unwrap();
            let public = serde_json::to_string(&super::super::ServerView::from(&server)).unwrap();
            assert!(
                !public.contains("secret")
                    && !public.contains("password")
                    && !public.contains("outbounds")
            );
            let cached: VpnServer =
                serde_json::from_slice(&serde_json::to_vec(&server).unwrap()).unwrap();
            let p_plan = plan(cached.xray.as_ref().unwrap(), "172.19.0.1/30", "192.0.2.1");
            // `plan["profile"]` stays pristine so `matches_boot_plan` compares the canonical profile.
            assert!(matches_boot_plan(&cached, &p_plan));
            let c = helper_config(&p_plan).unwrap().unwrap();
            assert_eq!(c["inbounds"][1]["protocol"], "tun");
            assert_eq!(c["inbounds"][1]["settings"]["autoSystemRoutingTable"], json!(["0.0.0.0/0"]));
            assert_eq!(c["inbounds"][0]["listen"], "127.0.0.1");
            // Endpoint address is rewritten to the pre-resolved IPv4 literal while SNI stays intact.
            let mut expected_out0 = p["outbounds"][0].clone();
            apply_dial(&mut expected_out0, "192.0.2.1").unwrap();
            assert_eq!(c["outbounds"][0], expected_out0);
            if p.get("routing").is_some() {
                assert_eq!(c["dns"], p["dns"]);
                assert_eq!(c["routing"], p["routing"]);
                assert_eq!(c["outbounds"].as_array().unwrap()[1..], p["outbounds"].as_array().unwrap()[1..]);
            }
        }
        assert!(helper_config(&json!({"inbounds":[]})).unwrap().is_none());
    }
    #[test]
    fn rejects_dangerous_or_unrepresentable_profile_features_twice() {
        for key in [
            "api",
            "reverse",
            "stats",
            "transport",
            "observatory",
            "fakedns",
            "metrics",
            "services",
        ] {
            let mut p = hysteria();
            p[key] = json!({});
            assert!(import(&p).is_none());
            assert!(helper_config(&plan(&p, "172.19.0.1/30", "192.0.2.1")).is_err());
        }
        let mut p = hysteria();
        p["outbounds"][0]["streamSettings"]["tlsSettings"]["allowInsecure"] = json!(true);
        assert!(import(&p).is_none());
        let mut p = graph();
        p["routing"]["rules"][0]["domain"] = json!(["ext:secrets.dat:foo"]);
        assert!(import(&p).is_none());
        let mut p = graph();
        p["outbounds"][0]["streamSettings"]["sockopt"]["dialerProxy"] = json!("missing");
        assert!(import(&p).is_none());
        let mut p = graph();
        p["inbounds"] = json!([{"listen":"0.0.0.0","port":1080,"protocol":"socks"}]);
        assert!(import(&p).is_none());
        let mut p = hysteria();
        p["log"] = json!({"access":"some-path","error":"something-else"});
        let c = helper_config(&plan(&p, "172.19.0.1/30", "192.0.2.1")).unwrap().unwrap();
        // Profile-supplied log paths are always discarded; TUN runs with warning level and access logs disabled on helper stdio.
        assert_eq!(c["log"], json!({"loglevel":"warning","access":"none"}));
        assert!(helper_config(&plan(&p, "1.2.3.4/0", "192.0.2.1")).is_err());
        assert!(helper_config(&plan(&p, "172.19.0.1/30", "192.0.2.1")).is_ok());
        // SSRF / invalid pre-resolved dials and legacy v1 plans without `dial` are rejected.
        for bad_dial in ["127.0.0.1", "0.0.0.0", "224.0.0.1", "255.255.255.255", "169.254.1.1", "evil.example", ""] {
            assert!(helper_config(&plan(&p, "172.19.0.1/30", bad_dial)).is_err(), "accepted bad dial {bad_dial}");
        }
        let legacy_v1 = json!({"engine":"unidtk-xray-v1","profile":p,"tun":"172.19.0.1/30"});
        assert!(helper_config(&legacy_v1).is_err());
    }
    #[test]
    fn dial_substitution_preserves_implicit_tls_sni_and_transport_hosts() {
        let ws_tls = json!({"remarks":"ws-no-sni","outbounds":[{
            "protocol":"vless","tag":"proxy",
            "settings":{"address":"edge.example.com","port":443,"id":"11111111-2222-4333-8444-555555555555","encryption":"none","flow":"xtls-rprx-vision"},
            "streamSettings":{"network":"ws","security":"tls","tlsSettings":{},"wsSettings":{"path":"/ws"}}
        }]});
        let c = helper_config(&plan(&ws_tls, "172.19.0.1/30", "31.77.122.6")).unwrap().unwrap();
        assert_eq!(c["outbounds"][0]["settings"]["address"], "31.77.122.6");
        assert_eq!(c["outbounds"][0]["streamSettings"]["tlsSettings"]["serverName"], "edge.example.com");
        assert_eq!(c["outbounds"][0]["streamSettings"]["wsSettings"]["host"], "edge.example.com");

        // Explicit SNI / WS Host must never be overwritten.
        let mut explicit = ws_tls.clone();
        explicit["outbounds"][0]["streamSettings"]["tlsSettings"]["serverName"] = json!("cdn.example.net");
        explicit["outbounds"][0]["streamSettings"]["wsSettings"]["headers"] = json!({"Host":"cdn.example.net"});
        let c2 = helper_config(&plan(&explicit, "172.19.0.1/30", "31.77.122.6")).unwrap().unwrap();
        assert_eq!(c2["outbounds"][0]["streamSettings"]["tlsSettings"]["serverName"], "cdn.example.net");
        assert!(c2["outbounds"][0]["streamSettings"]["wsSettings"].get("host").is_none());

        // xHTTP host preserved when omitted.
        let xhttp = json!({"remarks":"xhttp","outbounds":[{
            "protocol":"vless","tag":"proxy",
            "settings":{"address":"xh.example.com","port":443,"id":"11111111-2222-4333-8444-555555555555","encryption":"none"},
            "streamSettings":{"network":"xhttp","security":"tls","tlsSettings":{},"xhttpSettings":{"path":"/x"}}
        }]});
        let c3 = helper_config(&plan(&xhttp, "172.19.0.1/30", "31.77.122.6")).unwrap().unwrap();
        assert_eq!(c3["outbounds"][0]["settings"]["address"], "31.77.122.6");
        assert_eq!(c3["outbounds"][0]["streamSettings"]["tlsSettings"]["serverName"], "xh.example.com");
        assert_eq!(c3["outbounds"][0]["streamSettings"]["xhttpSettings"]["host"], "xh.example.com");
    }
    #[test]
    fn default_xray_tun_has_split_tcp_dns_ru_cidrs_and_selective_quic_block() {
        let vless = json!({"remarks":"vision","outbounds":[{
            "protocol":"vless","tag":"proxy",
            "settings":{"address":"winter.example","port":443,"id":"11111111-2222-4333-8444-555555555555","encryption":"none","flow":"xtls-rprx-vision"},
            "streamSettings":{"network":"raw","security":"tls","tlsSettings":{"serverName":"winter.example"}}
        }]});
        let c = helper_config(&plan(&vless, "172.19.0.1/30", "31.77.122.6")).unwrap().unwrap();
        // Warning-only error log with access logs disabled (no per-connection disk churn).
        assert_eq!(c["log"]["loglevel"], "warning");
        assert_eq!(c["log"]["access"], "none");
        // IPv4-only TUN route.
        assert_eq!(c["inbounds"][1]["settings"]["autoSystemRoutingTable"], json!(["0.0.0.0/0"]));
        // Split TCP DNS with skipFallback:true on domestic RU servers.
        let dns_servers = c["dns"]["servers"].as_array().unwrap();
        assert_eq!(c["dns"]["queryStrategy"], "UseIPv4");
        assert!(dns_servers.iter().any(|s| s["address"] == "tcp+local://77.88.8.8" && s["skipFallback"] == true));
        assert!(dns_servers.iter().any(|s| s["address"] == "tcp://8.8.8.8"));
        assert!(dns_servers.iter().any(|s| s["address"] == "tcp://1.1.1.1"));
        // Routing: IPIfNonMatch, DNS hijack, multicast block, LAN direct, RU domains & CIDRs direct, UDP/443 block.
        assert_eq!(c["routing"]["domainStrategy"], "IPIfNonMatch");
        let rules = c["routing"]["rules"].as_array().unwrap();
        assert!(rules.iter().any(|r| r["port"] == "53" && r["outboundTag"] == "unidtk-dns-out"));
        assert!(rules.iter().any(|r| r["inboundTag"] == json!(["unidtk-dns-in"]) && r["outboundTag"] == "proxy"));
        assert!(rules.iter().any(|r| r["outboundTag"] == "unidtk-block" && r["ip"].as_array().is_some_and(|a| a.iter().any(|v| v == "224.0.0.0/4"))));
        assert!(rules.iter().any(|r| r["outboundTag"] == "unidtk-direct" && r["ip"].as_array().is_some_and(|a| a.iter().any(|v| v == "192.168.0.0/16"))));
        assert!(rules.iter().any(|r| r["outboundTag"] == "unidtk-direct" && r["domain"].as_array().is_some_and(|a| a.iter().any(|v| v == "domain:ru"))));
        assert!(rules.iter().any(|r| r["outboundTag"] == "unidtk-direct" && r["ip"].as_array().is_some_and(|a| a.len() >= 5_000)));
        assert!(rules.iter().any(|r| r["network"] == "udp" && r["port"] == "443" && r["outboundTag"] == "unidtk-block"));

        // Hysteria 2 carries native UDP/443 — must NOT block UDP/443.
        let hy = helper_config(&plan(&hysteria(), "172.19.0.1/30", "31.77.122.6")).unwrap().unwrap();
        let hy_rules = hy["routing"]["rules"].as_array().unwrap();
        assert!(!hy_rules.iter().any(|r| r["network"] == "udp" && r["port"] == "443" && r["outboundTag"] == "unidtk-block"));
    }
    fn via_http(raw: Vec<u8>) -> crate::subscription::Fetched {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            let mut req = vec![];
            while req.len() < 8192 && !req.ends_with(b"\r\n\r\n") {
                let mut c = [0];
                socket.read_exact(&mut c).unwrap();
                req.push(c[0]);
            }
            let req = String::from_utf8_lossy(&req).to_lowercase();
            assert!(
                !req.contains("hwid")
                    && !req.contains("x-device")
                    && req.contains("user-agent: unidtk/")
            );
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",raw.len()).unwrap();
            socket.write_all(&raw).unwrap();
        });
        let result =
            crate::subscription::fetch(&format!("http://{addr}/x/{}", "a".repeat(64))).unwrap();
        server.join().unwrap();
        result
    }
    #[test]
    fn resolver_refresh_uses_no_device_identity_and_mixed_engines() {
        let mut masked = json!({"remarks":"mask","outbounds":[{"protocol":"vless","tag":"proxy",
            "settings":{"address":"test.invalid","port":443,"id":"11111111-2222-4333-8444-555555555555","encryption":"none"},
            "streamSettings":{"network":"raw","security":"tls","tlsSettings":{"serverName":"test.invalid"},
                "finalmask":{"tcp":[{"type":"fragment","settings":{"packets":"tlshello","length":"100-200","interval":"10-20"}}]}}}]});
        let mut p = vec![hysteria(), graph(), masked.clone()];
        let stream = masked["outbounds"][0]["streamSettings"]
            .as_object_mut()
            .unwrap();
        stream.remove("finalmask");
        p.push(masked.clone());
        for network in ["ws", "grpc", "xhttp"] {
            let mut v = masked.clone();
            let s = &mut v["outbounds"][0]["streamSettings"];
            s["network"] = json!(network);
            if network != "grpc" {
                s[format!("{network}Settings")] = json!({"path":"/test"});
            }
            p.push(v);
        }
        let response = via_http(serde_json::to_vec(&p).unwrap());
        assert_eq!((response.servers.len(), response.skipped), (7, 0));
        assert!(response.servers[3].xray.is_none());
        let native_plan = plan(
            response.servers[0].xray.as_ref().unwrap(),
            "172.19.0.1/30",
            "192.0.2.1",
        );
        let simple_plan = json!({"outbounds":[{"type":"vless"}]});
        assert!(matches_boot_plan(&response.servers[0], &native_plan));
        assert!(matches_boot_plan(&response.servers[3], &simple_plan));
        assert!(!matches_boot_plan(&response.servers[0], &simple_plan));
        assert!(!matches_boot_plan(&response.servers[3], &native_plan));
        assert!(!matches_boot_plan(&response.servers[1], &native_plan));
        assert!(response.servers[2].xray.as_ref().unwrap()["outbounds"] == p[2]["outbounds"]);
        let configs = probe_configs(&response.servers, 30201, &HashMap::new()).unwrap();
        assert_eq!(configs.len(), 2);
        let sb =
            super::super::build_multi_ping_config(&response.servers, 30201, &Default::default());
        assert_eq!(sb["inbounds"].as_array().unwrap().len(), 1);
        assert_eq!(sb["inbounds"][0]["listen_port"], 30204);
    }
    #[test]
    fn repeated_display_labels_stay_individually_selectable() {
        let first = import(&hysteria()).unwrap();
        let mut other = import(&graph()).unwrap();
        other.tag = first.tag.clone();
        let mut reserved = first.clone();
        reserved.tag = format!("{} (2)", first.tag);
        let source = vec![first, other.clone(), reserved, other];
        let rows = crate::keyed(source.clone(), "group");
        let keys = rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>();
        assert_eq!(
            keys,
            [
                "group/fixture",
                "group/fixture (3)",
                "group/fixture (2)",
                "group/fixture (4)"
            ]
        );
        assert_eq!(
            crate::keyed(source, "group")
                .iter()
                .map(|r| r.key.clone())
                .collect::<Vec<_>>(),
            keys
        );
        for row in &rows {
            let (selected, fallback) = crate::pick_server(&rows, Some(&row.key), None).unwrap();
            assert!(!fallback && selected.xray == row.xray);
        }
    }

    #[test]
    #[ignore = "requires the pinned official Windows Xray binary; loopback only"]
    fn native_engine_validates_tun_and_answers_loopback_socks() {
        let x = core();
        check_image(&x).unwrap();
        for p in [hysteria(), graph(), trojan_fragment_dialer()] {
            let cfg = helper_config(&plan(&p, "172.19.0.1/30", "192.0.2.1"))
                .unwrap()
                .unwrap();
            test_config(&x, &cfg).unwrap();
        }
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut p = hysteria();
        p["outbounds"][0]["settings"]["address"] = json!("127.0.0.1");
        let cfg = render(&p, port, None, None).unwrap();
        // Exercise both real engines on the same ephemeral loopback port. No
        // live credential, remote destination, TUN interface or scheduled task.
        let sing = x.parent().unwrap().join("sing-box.exe");
        let simple = json!({"remarks":"synthetic-switch","outbounds":[{
            "protocol":"vless", "tag":"proxy",
            "settings":{"id":"11111111-2222-4333-8444-555555555555",
                "address":"127.0.0.1","port":443,"encryption":"none"},
            "streamSettings":{"network":"raw","security":"tls","tlsSettings":{"serverName":"test.invalid"}}
        }]});
        let servers = via_http(serde_json::to_vec(&vec![simple]).unwrap()).servers;
        assert!(servers.len() == 1 && servers[0].xray.is_none());
        let sb = crate::build_multi_ping_config(&servers, port, &Default::default());
        let path = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                "loopback-switch-{}-{}.json",
                std::process::id(),
                port
            ));
        // Our pinned sing-box build only reads files. Write this synthetic
        // fixture (never the private sample) once and discard it on unwinding.
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let mut f = std::fs::File::create_new(&path).unwrap();
        let _fixture = Fixture(path.clone());
        serde_json::to_writer(&mut f, &sb).unwrap();
        drop(f);
        for use_native in [false, true, false] {
            let child = if use_native {
                execute(&x, &cfg, CREATE_NO_WINDOW, false, None).unwrap()
            } else {
                Command::new(&sing)
                    .args(["run", "-c"])
                    .arg(&path)
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            };
            greet_loopback(ProbeChildren(vec![child]), port);
        }
        println!("SWITCH_OK sing-box Xray sing-box; 3 SOCKS greetings on one loopback port");
    }

    fn greet_loopback(mut guard: ProbeChildren, port: u16) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sock = loop {
            if let Ok(sock) = TcpStream::connect(("127.0.0.1", port)) {
                break sock;
            }
            assert!(Instant::now() < deadline && guard.0[0].try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(25));
        };
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        sock.write_all(&[5, 1, 0]).unwrap();
        let mut ack = [0; 2];
        sock.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [5, 0]);
        assert!(guard.0[0].try_wait().unwrap().is_none());
        // Never send a destination or start a TUN.
        drop(sock);
        drop(guard);
    }
    #[test]
    #[ignore = "private fixture on stdin, no real provider requests or TUN"]
    fn validate_private_resolver_snapshot() {
        let mut raw = Vec::new();
        std::io::stdin()
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut raw)
            .unwrap();
        assert!(raw.len() < 4 * 1024 * 1024);
        let source: Vec<Value> = serde_json::from_slice(&raw).unwrap();
        let result = via_http(raw);
        let n = result.servers.len();
        let exe = core();
        check_image(&exe).unwrap();
        let mut native = 0;
        let mut rejected = 0;
        let mut flat = 0;
        // Preserve the order, including repeated display labels. No provider
        // or subscription names are baked into the test or written to its log.
        let mut ordered = true;
        for (index, server) in result.servers.iter().enumerate() {
            let original = &source[index];
            if original["remarks"].as_str().map(str::trim) != Some(server.tag.as_str()) {
                ordered = false;
                continue;
            }
            if let Some(p) = server.xray.as_ref() {
                assert!(
                    p["outbounds"] == original["outbounds"]
                        && p["dns"] == original["dns"]
                        && p["routing"] == original["routing"]
                );
                let cfg = helper_config(&plan(p, "172.19.0.1/30", "192.0.2.1"))
                    .unwrap()
                    .unwrap();
                if test_config(&exe, &cfg).is_ok() {
                    native += 1;
                } else {
                    rejected += 1;
                }
            } else {
                let c = crate::build_singbox_outbound(server, "proxy", "192.0.2.1");
                assert!(
                    c["tls"]["enabled"] == true
                        && c["tls"].get("insecure").is_none_or(|v| v == false)
                );
                flat += 1;
            }
        }
        let probes = probe_configs(&result.servers, 30000, &HashMap::new()).unwrap();
        let batch_ok = probes
            .iter()
            .filter(|v| test_config(&exe, v).is_ok())
            .count();
        let keyed = crate::keyed(result.servers, "fixture");
        let unique = keyed.iter().map(|s| &s.key).collect::<HashSet<_>>().len();
        let mut inner = crate::RuntimeInner::default();
        inner.servers = keyed;
        inner.groups.push(crate::Group {
            id: "fixture".into(),
            host: "fixture.invalid".into(),
            title: None,
            refusal: None,
            comments: Vec::new(),
            error: None,
        });
        let view = crate::groups_view(&inner);
        let visible = view["groups"][0]["servers"].as_array().unwrap().len();
        // Test binaries only. Pipe the real public list into the native picker's
        // reply handler, with neither raw outbounds nor endpoint addresses.
        if let Some(bin) = std::env::var_os("UNIDTK_PRIVATE_PICKER_TEST") {
            let bin = PathBuf::from(bin).canonicalize().unwrap();
            let own = std::env::current_exe().unwrap().canonicalize().unwrap();
            // Cargo on this checkout uses build/<crate>/<hash>/out,
            // not a shared deps directory. Accept only the peer test binary.
            let shared_deps = own.parent() == bin.parent()
                && own
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|s| s == "deps");
            let build_peer = own.ancestors().nth(4).is_some_and(|root| {
                root.file_name().is_some_and(|s| s == "build")
                    && bin.ancestors().nth(4) == Some(root)
                    && bin.ancestors().nth(3) == Some(root.join("unidtk-native-vpn").as_path())
                    && bin
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|v| v == "out")
            });
            assert!(shared_deps || build_peer);
            let file = bin.file_name().unwrap().to_str().unwrap();
            assert!(file
                .strip_prefix("unidtk_native_vpn-")
                .and_then(|s| s.strip_suffix(".exe"))
                .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())));
            if build_peer {
                let hash = bin
                    .ancestors()
                    .nth(2)
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(file == format!("unidtk_native_vpn-{hash}.exe"));
            }
            let mut display = view.clone();
            for row in display["groups"][0]["servers"].as_array_mut().unwrap() {
                row.as_object_mut()
                    .unwrap()
                    .retain(|k, _| k == "key" || k == "tag");
            }
            let mut child = Command::new(bin)
                .args([
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                    "picker_accepts_private_backend_view",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            serde_json::to_writer(child.stdin.take().unwrap(), &display).unwrap();
            let received = child.wait_with_output().unwrap();
            assert!(
                received.status.success()
                    && String::from_utf8_lossy(&received.stdout)
                        .contains(&format!("PICKER_COUNT={visible}"))
            );
            println!("NATIVE_PICKER confirmed={visible}");
        }

        println!("RESULT total={} imported={} view={} unique={} skipped={} ordered={} native_valid={} native_rejected={} basic={} probe_configs={}/{}",source.len(),n,visible,unique,result.skipped,ordered,native,rejected,flat,batch_ok,probes.len());
        assert!(ordered && native + flat == n);
        assert_eq!(
            (n, unique, visible, result.skipped, rejected, batch_ok),
            (source.len(), n, n, 0, 0, probes.len())
        );
    }
}
