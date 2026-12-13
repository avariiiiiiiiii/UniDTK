use super::VpnServer;
use serde_json::{Map, Value};

const MAX_PROFILES: usize = 1024;
type Object = Map<String, Value>;

fn only(object: &Object, keys: &[&str]) -> bool {
    object.keys().all(|key| keys.contains(&key.as_str()))
}

fn one(array: &Value) -> Option<&Value> {
    let a = array.as_array()?;
    (a.len() == 1).then(|| &a[0])
}

fn opt_str<'a>(object: &'a Object, key: &str, default: &'a str) -> Option<&'a str> {
    match object.get(key) {
        Some(value) => value.as_str(),
        None => Some(default),
    }
}

fn local_wrapper(inbound: &Value) -> bool {
    let Some(i) = inbound.as_object() else { return false; };
    let Some(proto) = i.get("protocol").and_then(Value::as_str) else { return false; };
    only(i, &["listen", "port", "protocol", "settings", "tag"])
        && i.get("listen").and_then(Value::as_str) == Some("127.0.0.1")
        && matches!(proto, "socks" | "http")
        && i.get("settings").and_then(Value::as_object).is_none_or(|s|
            s.is_empty() || (proto == "socks" && s.len() == 1 && s.get("udp").and_then(Value::as_bool) == Some(true)))
        && i.get("settings").is_none_or(Value::is_object)
}

fn convert(profile: &Value) -> Option<VpnServer> {
    let p = profile.as_object()?;
    // Profile-wide routing, DNS, policy and other behavior cannot be projected
    // onto one sing-box outbound. Only the local aggregation wrapper is inert.
    if !only(p, &["remarks", "meta", "outbounds", "inbounds", "log"])
        || !p.get("inbounds").is_none_or(|v| v.as_array().is_some_and(|a| a.iter().all(local_wrapper)))
    {
        return None;
    }
    let outbound = one(p.get("outbounds")?)?.as_object()?;
    if !only(outbound, &["tag", "protocol", "settings", "streamSettings"]) {
        return None;
    }
    let protocol = outbound.get("protocol")?.as_str()?;
    let settings = outbound.get("settings")?.as_object()?;
    let (endpoint, auth, flow) = match protocol {
        "vless" if only(settings, &["vnext"]) => {
            let ep = one(settings.get("vnext")?)?.as_object()?;
            if !only(ep, &["address", "port", "users"]) { return None; }
            let user = one(ep.get("users")?)?.as_object()?;
            if !only(user, &["id", "flow", "encryption", "level"])
                || opt_str(user, "encryption", "none")? != "none"
                || !user.get("level").is_none_or(|v| v.as_u64() == Some(0))
            {
                return None;
            }
            let auth = user.get("id")?.as_str()?;
            let flow = opt_str(user, "flow", "")?;
            if !matches!(flow, "" | "xtls-rprx-vision") { return None; }
            (ep, auth, flow)
        }
        // Current Xray/libXray serializes one VLESS outbound in this flat form.
        "vless" if only(settings, &["address", "port", "id", "flow", "encryption", "level"]) => {
            if opt_str(settings, "encryption", "none")? != "none"
                || !settings.get("level").is_none_or(|v| v.as_u64() == Some(0))
            {
                return None;
            }
            let flow = opt_str(settings, "flow", "")?;
            if !matches!(flow, "" | "xtls-rprx-vision") { return None; }
            (settings, settings.get("id")?.as_str()?, flow)
        }
        "trojan" if only(settings, &["servers"]) => {
            let ep = one(settings.get("servers")?)?.as_object()?;
            if !only(ep, &["address", "port", "password", "level"])
                || !ep.get("level").is_none_or(|v| v.as_u64() == Some(0))
            {
                return None;
            }
            (ep, ep.get("password")?.as_str()?, "")
        }
        _ => return None,
    };
    let host = endpoint.get("address")?.as_str()?;
    let port = u16::try_from(endpoint.get("port")?.as_u64()?).ok()?;
    if host.is_empty() || host.len() > 253 || host.chars().any(|c| !c.is_ascii_alphanumeric() && !".-:[]".contains(c))
        || auth.is_empty() || auth.len() > 1024 || auth.chars().any(char::is_control)
    {
        return None;
    }
    let tag = opt_str(p, "remarks", "")?.trim();
    let tag: String = if tag.is_empty() { format!("{host}:{port}") } else {
        tag.chars().filter(|c| !c.is_control()).take(200).collect()
    };
    let empty = Object::new();
    let stream = match outbound.get("streamSettings") {
        Some(v) => v.as_object()?,
        None => &empty,
    };
    if !only(stream, &["network", "security", "tcpSettings", "rawSettings", "realitySettings", "tlsSettings"])
        || !matches!(opt_str(stream, "network", "tcp")?, "tcp" | "raw")
        || stream.contains_key("tcpSettings") && stream.contains_key("rawSettings")
    {
        return None;
    }
    if let Some(tcp) = stream.get("tcpSettings").or_else(||stream.get("rawSettings")) {
        let tcp = tcp.as_object()?;
        if !only(tcp, &["header"]) || !tcp.get("header").is_none_or(|v|
            v.as_object().is_some_and(|h| only(h, &["type"]) && h.get("type").and_then(Value::as_str) == Some("none"))) {
            return None;
        }
    }
    let security = opt_str(stream, "security", "none")?;
    let mut sni = "";
    let mut fp = "";
    let mut pbk = "";
    let mut sid = "";
    let mut tls_alpn = Vec::new();
    match security {
        "reality" if !stream.contains_key("tlsSettings") => {
            let reality = stream.get("realitySettings")?.as_object()?;
            if !only(reality, &["serverName", "fingerprint", "publicKey", "password", "shortId", "spiderX", "show"])
                || !reality.get("show").is_none_or(|v| v.as_bool() == Some(false))
                || !matches!(opt_str(reality, "spiderX", "")?, "" | "/")
            {
                return None;
            }
            sni = reality.get("serverName")?.as_str()?;
            fp = reality.get("fingerprint")?.as_str()?;
            // Xray renamed client publicKey to password; both mean the same X25519 key.
            let old = opt_str(reality, "publicKey", "")?;
            let new = opt_str(reality, "password", "")?;
            if !old.is_empty() && !new.is_empty() && old != new { return None; }
            pbk = if new.is_empty() { old } else { new };
            sid = opt_str(reality, "shortId", "")?;
            if sni.is_empty() || fp.is_empty() || pbk.is_empty() { return None; }
        }
        "tls" if !stream.contains_key("realitySettings") => {
            let tls = match stream.get("tlsSettings") { Some(v) => v.as_object()?, None => &empty };
            if !only(tls, &["serverName", "fingerprint", "allowInsecure", "alpn"])
                || !tls.get("allowInsecure").is_none_or(|v| v.as_bool() == Some(false))
            {
                return None;
            }
            sni = opt_str(tls, "serverName", host)?;
            fp = opt_str(tls, "fingerprint", "")?;
            if let Some(alpn) = tls.get("alpn") {
                for value in alpn.as_array()? {
                    let s = value.as_str()?;
                    if !matches!(s, "h2" | "http/1.1") { return None; }
                    tls_alpn.push(s.to_string());
                }
            }
        }
        "none" if !stream.contains_key("tlsSettings") && !stream.contains_key("realitySettings")
            && protocol == "vless" && flow.is_empty() => {}
        _ => return None,
    }
    Some(VpnServer {
        tag, protocol: protocol.into(), uuid: auth.into(), host: host.into(), port,
        network: "tcp".into(), security: security.into(), sni: sni.into(), fp: fp.into(),
        pbk: pbk.into(), sid: sid.into(), flow: flow.into(), path: "/".into(),
        service_name: String::new(), key: String::new(), group: String::new(),
        tls_insecure: false, tls_alpn: Some(tls_alpn), xray: None,
    })
}

pub(super) fn parse(text: &str) -> Result<(Vec<VpnServer>, usize), String> {
    let body: Value = serde_json::from_str(text).map_err(|_| "invalid Xray JSON subscription".to_string())?;
    let rows = match &body {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(_) => std::slice::from_ref(&body),
        _ => return Err("unsupported Xray subscription envelope".into()),
    };
    let mut servers = Vec::new();
    let mut skipped = rows.len().saturating_sub(MAX_PROFILES);
    for row in rows.iter().take(MAX_PROFILES) {
        match convert(row).or_else(|| crate::xray_core::import(row)) {
            Some(server) => servers.push(server),
            None => skipped += 1,
        }
    }
    Ok((servers, skipped))
}
