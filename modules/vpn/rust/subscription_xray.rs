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
        && matches!(i.get("listen").and_then(Value::as_str), Some("127.0.0.1" | "::1"))
        && matches!(proto, "socks" | "http")
        && i.get("settings").and_then(Value::as_object).is_none_or(|s| {
            s.is_empty()
                || (proto == "socks"
                    && s.len() == 1
                    && s.get("udp").and_then(Value::as_bool) == Some(true))
        })
        && i.get("settings").is_none_or(Value::is_object)
}

/// Parses an Xray fragment settings object (`finalmask.tcp[].settings` or
/// `freedom.settings.fragment`) into `(tls_fragment, tls_record_fragment)`.
fn parse_fragment_settings(settings: &Value) -> Option<(bool, bool)> {
    let obj = settings.as_object()?;
    if !only(
        obj,
        &[
            "packets", "length", "lengths", "interval", "delay", "delays", "maxSplit", "maxsplit",
        ],
    ) {
        return None;
    }
    let packets = opt_str(obj, "packets", "tlshello")?.trim();
    if packets.is_empty() {
        return None;
    }
    let record_fragment = !packets.eq_ignore_ascii_case("tlshello");
    Some((true, record_fragment))
}

fn parse_finalmask(mask: &Value) -> Option<(bool, bool)> {
    let obj = mask.as_object()?;
    if !only(obj, &["tcp"]) {
        return None;
    }
    let list = obj.get("tcp")?.as_array()?;
    if list.is_empty() || list.len() > 8 {
        return None;
    }
    let mut tls_fragment = false;
    let mut tls_record_fragment = false;
    for entry in list {
        let item = entry.as_object()?;
        if !only(item, &["type", "settings"]) || item.get("type").and_then(Value::as_str) != Some("fragment") {
            return None;
        }
        let (frag, rec) = match item.get("settings") {
            Some(s) => parse_fragment_settings(s)?,
            None => (true, false),
        };
        tls_fragment |= frag;
        tls_record_fragment |= rec;
    }
    Some((tls_fragment, tls_record_fragment))
}

fn parse_sockopt(opt: &Value, allow_dialer: bool) -> Option<Option<&str>> {
    let obj = opt.as_object()?;
    if !only(
        obj,
        &[
            "dialerProxy",
            "domainStrategy",
            "tcpFastOpen",
            "tcpKeepAliveIdle",
            "tcpKeepAliveInterval",
            "tcpUserTimeout",
            "tcpNoDelay",
            "tcpCongestion",
            "tcpMptcp",
            "tcpMaxSeg",
            "happyEyeballs",
            "customSockopt",
        ],
    ) {
        return None;
    }
    let dialer = match obj.get("dialerProxy") {
        None => None,
        Some(v) => {
            let s = v.as_str()?.trim();
            if s.is_empty() {
                None
            } else if allow_dialer {
                Some(s)
            } else {
                return None;
            }
        }
    };
    if let Some(custom) = obj.get("customSockopt") {
        let arr = custom.as_array()?;
        if arr.len() > 1
            || !arr.iter().all(|v| {
                v.as_object().is_some_and(|o| {
                    only(o, &["opt", "type", "value"])
                        && o.get("type").and_then(Value::as_str) == Some("int")
                })
            })
        {
            return None;
        }
    }
    Some(dialer)
}

/// Resolves an optional `dialerProxy` referencing a `freedom` fragment outbound in `outbounds[1..]`.
fn resolve_aux_outbounds(outbounds: &[Value], dialer: Option<&str>) -> Option<(bool, bool)> {
    let mut tls_fragment = false;
    let mut tls_record_fragment = false;
    let mut dialer_found = dialer.is_none();
    for aux in &outbounds[1..] {
        let obj = aux.as_object()?;
        if !only(obj, &["tag", "protocol", "settings", "streamSettings"]) {
            return None;
        }
        let tag = obj.get("tag").and_then(Value::as_str).unwrap_or("");
        let is_dialer = dialer.is_some_and(|d| d == tag);
        match obj.get("protocol").and_then(Value::as_str)? {
            "freedom" => {
                if let Some(settings) = obj.get("settings") {
                    let s = settings.as_object()?;
                    if !only(s, &["fragment", "domainStrategy"]) {
                        return None;
                    }
                    if let Some(frag) = s.get("fragment") {
                        let (f, r) = parse_fragment_settings(frag)?;
                        if is_dialer {
                            tls_fragment |= f;
                            tls_record_fragment |= r;
                        }
                    }
                }
                if let Some(stream) = obj.get("streamSettings") {
                    let st = stream.as_object()?;
                    if !only(st, &["sockopt"]) {
                        return None;
                    }
                    if let Some(opt) = st.get("sockopt") {
                        parse_sockopt(opt, false)?;
                    }
                }
                if is_dialer {
                    dialer_found = true;
                }
            }
            "dns" | "blackhole" => {
                if is_dialer || obj.get("settings").is_some() || obj.get("streamSettings").is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    dialer_found.then_some((tls_fragment, tls_record_fragment))
}

pub(crate) fn convert(profile: &Value) -> Option<VpnServer> {
    let p = profile.as_object()?;
    // Profile-wide routing, DNS, policy and other behavior cannot be projected
    // onto one sing-box outbound. Only the local aggregation wrapper is inert.
    if !only(p, &["remarks", "meta", "outbounds", "inbounds", "log"])
        || !p
            .get("inbounds")
            .is_none_or(|v| v.as_array().is_some_and(|a| a.iter().all(local_wrapper)))
    {
        return None;
    }
    let outbounds = p.get("outbounds")?.as_array()?;
    if outbounds.is_empty() || outbounds.len() > 16 {
        return None;
    }
    let outbound = outbounds[0].as_object()?;
    if !only(outbound, &["tag", "protocol", "settings", "streamSettings", "mux"]) {
        return None;
    }
    if let Some(mux) = outbound.get("mux") {
        let m = mux.as_object()?;
        if m.get("enabled").and_then(Value::as_bool) == Some(true) {
            return None;
        }
    }
    let protocol = outbound.get("protocol")?.as_str()?;
    let settings = outbound.get("settings")?.as_object()?;
    let (endpoint, auth, flow) = match protocol {
        "vless" if only(settings, &["vnext"]) => {
            let ep = one(settings.get("vnext")?)?.as_object()?;
            if !only(ep, &["address", "port", "users"]) {
                return None;
            }
            let user = one(ep.get("users")?)?.as_object()?;
            if !only(user, &["id", "flow", "encryption", "level"])
                || opt_str(user, "encryption", "none")? != "none"
                || !user.get("level").is_none_or(|v| v.as_u64() == Some(0))
            {
                return None;
            }
            let auth = user.get("id")?.as_str()?;
            let flow = opt_str(user, "flow", "")?;
            if !matches!(flow, "" | "xtls-rprx-vision") {
                return None;
            }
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
            if !matches!(flow, "" | "xtls-rprx-vision") {
                return None;
            }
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
    if host.is_empty()
        || host.len() > 253
        || host
            .chars()
            .any(|c| !c.is_ascii_alphanumeric() && !".-:[]".contains(c))
        || auth.is_empty()
        || auth.len() > 1024
        || auth.chars().any(char::is_control)
    {
        return None;
    }
    let tag = opt_str(p, "remarks", "")?.trim();
    let tag: String = if tag.is_empty() {
        format!("{host}:{port}")
    } else {
        tag.chars().filter(|c| !c.is_control()).take(200).collect()
    };
    let empty = Object::new();
    let stream = match outbound.get("streamSettings") {
        Some(v) => v.as_object()?,
        None => &empty,
    };
    if !only(
        stream,
        &[
            "network",
            "security",
            "tcpSettings",
            "rawSettings",
            "wsSettings",
            "grpcSettings",
            "xhttpSettings",
            "splithttpSettings",
            "realitySettings",
            "tlsSettings",
            "finalmask",
            "finalMask",
            "sockopt",
        ],
    ) || (stream.contains_key("tcpSettings") && stream.contains_key("rawSettings"))
        || (stream.contains_key("xhttpSettings") && stream.contains_key("splithttpSettings"))
        || (stream.contains_key("finalmask") && stream.contains_key("finalMask"))
    {
        return None;
    }

    let dialer = match stream.get("sockopt") {
        Some(opt) => parse_sockopt(opt, true)?,
        None => None,
    };
    let (mut tls_fragment, mut tls_record_fragment) = resolve_aux_outbounds(outbounds, dialer)?;
    if let Some(mask) = stream.get("finalmask").or_else(|| stream.get("finalMask")) {
        let (frag, rec) = parse_finalmask(mask)?;
        tls_fragment |= frag;
        tls_record_fragment |= rec;
    }

    let raw_network = opt_str(stream, "network", "tcp")?;
    let mut path = "/".to_string();
    let mut service_name = String::new();
    let mut transport_host = String::new();
    let mut xhttp_mode = String::new();
    let network = match raw_network {
        "tcp" | "raw" => {
            if stream.contains_key("wsSettings")
                || stream.contains_key("grpcSettings")
                || stream.contains_key("xhttpSettings")
                || stream.contains_key("splithttpSettings")
            {
                return None;
            }
            if let Some(tcp) = stream.get("tcpSettings").or_else(|| stream.get("rawSettings")) {
                let tcp = tcp.as_object()?;
                if !only(tcp, &["header"])
                    || !tcp.get("header").is_none_or(|v| {
                        v.as_object().is_some_and(|h| {
                            only(h, &["type"]) && h.get("type").and_then(Value::as_str) == Some("none")
                        })
                    })
                {
                    return None;
                }
            }
            "tcp"
        }
        "ws" => {
            if let Some(ws) = stream.get("wsSettings") {
                let ws = ws.as_object()?;
                if !only(ws, &["path", "host", "headers", "heartbeatPeriod", "acceptProxyProtocol"])
                    || ws.get("acceptProxyProtocol").and_then(Value::as_bool) == Some(true)
                {
                    return None;
                }
                path = opt_str(ws, "path", "/")?.to_string();
                let mut h = opt_str(ws, "host", "")?.trim().to_string();
                if let Some(headers) = ws.get("headers") {
                    let hdrs = headers.as_object()?;
                    if !only(hdrs, &["Host", "host"]) {
                        return None;
                    }
                    if let Some(hh) = hdrs.get("Host").or_else(|| hdrs.get("host")).and_then(Value::as_str) {
                        let hh = hh.trim();
                        if !h.is_empty() && !hh.is_empty() && !h.eq_ignore_ascii_case(hh) {
                            return None;
                        }
                        if h.is_empty() {
                            h = hh.to_string();
                        }
                    }
                }
                transport_host = h;
            }
            "ws"
        }
        "grpc" => {
            if let Some(grpc) = stream.get("grpcSettings") {
                let grpc = grpc.as_object()?;
                if !only(
                    grpc,
                    &[
                        "serviceName",
                        "multiMode",
                        "authority",
                        "idle_timeout",
                        "health_check_timeout",
                        "permit_without_stream",
                        "initial_windows_size",
                        "user_agent",
                    ],
                ) {
                    return None;
                }
                service_name = opt_str(grpc, "serviceName", "")?.to_string();
            }
            "grpc"
        }
        "xhttp" | "splithttp" => {
            if let Some(xh) = stream
                .get("xhttpSettings")
                .or_else(|| stream.get("splithttpSettings"))
            {
                let xh = xh.as_object()?;
                if !only(
                    xh,
                    &[
                        "path",
                        "host",
                        "mode",
                        "xPaddingBytes",
                        "noGRPCHeader",
                        "scMaxEachPostBytes",
                        "scMinPostsIntervalMs",
                        "scMaxBufferedPosts",
                        "scStreamUpServerSecs",
                        "extra",
                    ],
                ) {
                    return None;
                }
                if let Some(extra) = xh.get("extra") {
                    let ex = extra.as_object()?;
                    if ex.contains_key("downloadSettings") {
                        return None;
                    }
                }
                path = opt_str(xh, "path", "/")?.to_string();
                transport_host = opt_str(xh, "host", "")?.trim().to_string();
                let mode = opt_str(xh, "mode", "")?.trim();
                if !matches!(mode, "" | "auto" | "packet-up" | "stream-up" | "stream-one") {
                    return None;
                }
                xhttp_mode = mode.to_string();
            }
            "xhttp"
        }
        _ => return None,
    };

    let security = opt_str(stream, "security", "none")?;
    let mut sni = "";
    let mut fp = "";
    let mut pbk = "";
    let mut sid = "";
    let mut tls_alpn = Vec::new();
    match security {
        "reality" if !stream.contains_key("tlsSettings") => {
            let reality = stream.get("realitySettings")?.as_object()?;
            if !only(
                reality,
                &[
                    "serverName",
                    "fingerprint",
                    "publicKey",
                    "password",
                    "shortId",
                    "spiderX",
                    "show",
                    "mldsa65Verify",
                ],
            ) || !reality.get("show").is_none_or(|v| v.as_bool() == Some(false))
                || !opt_str(reality, "mldsa65Verify", "")?.is_empty()
                || !matches!(opt_str(reality, "spiderX", "")?, "" | "/")
            {
                return None;
            }
            sni = reality.get("serverName")?.as_str()?;
            fp = reality.get("fingerprint")?.as_str()?;
            // Xray renamed client publicKey to password; both mean the same X25519 key.
            let old = opt_str(reality, "publicKey", "")?;
            let new = opt_str(reality, "password", "")?;
            if !old.is_empty() && !new.is_empty() && old != new {
                return None;
            }
            pbk = if new.is_empty() { old } else { new };
            sid = opt_str(reality, "shortId", "")?;
            if sni.is_empty() || fp.is_empty() || pbk.is_empty() {
                return None;
            }
        }
        "tls" if !stream.contains_key("realitySettings") => {
            let tls = match stream.get("tlsSettings") {
                Some(v) => v.as_object()?,
                None => &empty,
            };
            if !only(tls, &["serverName", "fingerprint", "allowInsecure", "alpn", "show"])
                || !tls.get("allowInsecure").is_none_or(|v| v.as_bool() == Some(false))
                || !tls.get("show").is_none_or(|v| v.as_bool() == Some(false))
            {
                return None;
            }
            sni = opt_str(tls, "serverName", host)?;
            fp = opt_str(tls, "fingerprint", "")?;
            if let Some(alpn) = tls.get("alpn") {
                for value in alpn.as_array()? {
                    let s = value.as_str()?;
                    if !matches!(s, "h2" | "http/1.1") {
                        return None;
                    }
                    tls_alpn.push(s.to_string());
                }
            }
        }
        "none"
            if !stream.contains_key("tlsSettings")
                && !stream.contains_key("realitySettings")
                && protocol == "vless"
                && flow.is_empty()
                && !tls_fragment
                && !tls_record_fragment => {}
        _ => return None,
    }
    Some(VpnServer {
        tag,
        protocol: protocol.into(),
        uuid: auth.into(),
        host: host.into(),
        port,
        network: network.into(),
        security: security.into(),
        sni: sni.into(),
        fp: fp.into(),
        pbk: pbk.into(),
        sid: sid.into(),
        flow: flow.into(),
        path,
        service_name,
        transport_host,
        xhttp_mode,
        key: String::new(),
        group: String::new(),
        tls_insecure: false,
        tls_alpn: Some(tls_alpn),
        tls_fragment,
        tls_record_fragment,
    })
}

pub(super) fn parse(text: &str) -> Result<(Vec<VpnServer>, usize), String> {
    let body: Value =
        serde_json::from_str(text).map_err(|_| "invalid Xray JSON subscription".to_string())?;
    let rows = match &body {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(_) => std::slice::from_ref(&body),
        _ => return Err("unsupported Xray subscription envelope".into()),
    };
    let mut servers = Vec::new();
    let mut skipped = rows.len().saturating_sub(MAX_PROFILES);
    for row in rows.iter().take(MAX_PROFILES) {
        match convert(row) {
            Some(server) => servers.push(server),
            None => skipped += 1,
        }
    }
    Ok((servers, skipped))
}
