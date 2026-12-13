use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct VisibleRequest {
    account_id: String,
    chat_id: String,
    message_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MessageRequest {
    account_id: String,
    chat_id: String,
    message_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LinkRequest {
    account_id: String,
    url: String,
}

fn session_epoch(runtime: &TelegramRuntime, account: &str) -> Result<u64, String> {
    let epoch = {
        let g = runtime.inner.lock().unwrap();
        if account.is_empty() || account != g.active_account_id {
            return Err("Telegram account changed".into());
        }
        g.account_epoch
    };
    if !ensure_started(&runtime.inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    Ok(epoch)
}

fn valid_chat(id: &str) -> Result<i64, String> {
    id.parse::<i64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or("Invalid Telegram chat ID".into())
}

fn valid_message(id: &str) -> Result<i64, String> {
    id.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or("Invalid Telegram message ID".into())
}

fn visible_payload(chat_id: i64, ids: Vec<i64>, forum: bool) -> Value {
    json!({
        "@type":"viewMessages", "chat_id":chat_id, "message_ids":ids,
        "source":{"@type": if forum { "messageSourceForumTopicHistory" } else { "messageSourceChatHistory" }},
        "force_read":false
    })
}

pub(super) fn view_visible(
    runtime: &TelegramRuntime,
    request: VisibleRequest,
) -> Result<(), String> {
    let epoch = session_epoch(runtime, &request.account_id)?;
    let chat_id = valid_chat(&request.chat_id)?;
    if request.message_ids.is_empty() || request.message_ids.len() > 100 {
        return Err("Invalid visible Telegram message batch".into());
    }
    let mut ids = request
        .message_ids
        .iter()
        .map(|id| valid_message(id))
        .collect::<Result<Vec<_>, _>>()?;
    ids.sort_unstable();
    ids.dedup();
    let inner = &runtime.inner;
    let forum = {
        let g = inner.lock().unwrap();
        if g.account_epoch != epoch || g.open_chat_id.as_deref() != Some(request.chat_id.as_str()) {
            return Err("Telegram chat is no longer open".into());
        }
        // Verify these IDs against the current window. A misaddressed batch
        // must not mark some other message read, and a pending local echo is
        // not an incoming server message.
        let mut scope = None;
        let keys = message_cache_keys_for_chat(&g.messages, &request.chat_id);
        for id in &ids {
            let id = id.to_string();
            let found = keys.iter().find_map(|(key, thread)| {
                g.messages.get(key).and_then(|rows| {
                    rows.iter()
                        .find(|m| m.id == id && m.from != "me" && m.sending_state.is_none())
                        .map(|m| m.message_thread_id.or(*thread))
                })
            });
            let Some(thread) = found else {
                return Err("Unknown incoming Telegram message".into());
            };
            if scope.is_some_and(|s| s != thread) {
                return Err("Visible messages cross Telegram topics".into());
            }
            scope = Some(thread);
        }
        scope.flatten().is_some()
    };
    // Not mark_read: no cache-wide clearing, last-ID fallback, or force_read.
    // TDLib emits its ordinary updateChatReadInbox/updateForumTopic result.
    td_request_scoped(
        inner,
        visible_payload(chat_id, ids, forum),
        Duration::from_secs(3),
        Some(epoch),
    )?;
    Ok(())
}

pub(super) fn message_actions(
    runtime: &TelegramRuntime,
    request: MessageRequest,
) -> Result<Value, String> {
    let epoch = session_epoch(runtime, &request.account_id)?;
    let mut answer = td_request_scoped(
        &runtime.inner,
        json!({
            "@type":"getMessageProperties",
            "chat_id":valid_chat(&request.chat_id)?,
            "message_id":valid_message(&request.message_id)?
        }),
        Duration::from_secs(4),
        Some(epoch),
    )?;
    if answer["@type"] != "messageProperties" {
        return Err("Unexpected Telegram message permissions".into());
    }
    if let Some(fields) = answer.as_object_mut() {
        fields.remove("@extra");
    }
    Ok(answer)
}

pub(super) fn can_retry_without_side_effects(message: &Value) -> bool {
    let state = &message["sending_state"];
    message["is_outgoing"] == true
        && state["@type"] == "messageSendingStateFailed"
        && state["can_retry"] == true
        && state["retry_after"]
            .as_f64()
            .is_some_and(|delay| delay <= 0.0)
        && json_i64(state.get("required_paid_message_star_count")) == Some(0)
        && ![
            "need_another_sender",
            "need_another_reply_quote",
            "need_drop_reply",
        ]
        .iter()
        .any(|k| state[*k] != false)
}

pub(super) fn retry_message(
    runtime: &TelegramRuntime,
    request: MessageRequest,
) -> Result<TelegramMessage, String> {
    let epoch = session_epoch(runtime, &request.account_id)?;
    let chat_id = valid_chat(&request.chat_id)?;
    let message_id = valid_message(&request.message_id)?;
    let inner = &runtime.inner;
    let message = td_request_scoped(
        inner,
        json!({
            "@type":"getMessage", "chat_id":chat_id,"message_id":message_id
        }),
        Duration::from_secs(4),
        Some(epoch),
    )?;
    if message["@type"] != "message"
        || json_i64(message.get("id")) != Some(message_id)
        || json_i64(message.get("chat_id")) != Some(chat_id)
        || !can_retry_without_side_effects(&message)
    {
        return Err("Telegram cannot retry this message unchanged and without payment".into());
    }
    let response = td_request_scoped(
        inner,
        json!({
            "@type":"resendMessages", "chat_id":chat_id, "message_ids":[message_id],
            "paid_message_star_count":0
        }),
        Duration::from_secs(8),
        Some(epoch),
    )?;
    let row = response["messages"]
        .as_array()
        .and_then(|a| (a.len() == 1).then(|| &a[0]))
        .filter(|m| m["@type"] == "message" && json_i64(m.get("chat_id")) == Some(chat_id))
        .ok_or("Unexpected Telegram retry response")?;
    let mut g = inner.lock().unwrap();
    if g.account_epoch != epoch {
        return Err("Telegram account changed".into());
    }
    Ok(g.parse_message(row))
}

#[derive(Debug, PartialEq, Eq)]
enum PublicLink<'a> {
    Chat(&'a str),
    Message(&'a str, i64),
}

fn parse_public_link(input: &str) -> Option<PublicLink<'_>> {
    if input.len() > 180
        || input
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b'%' | b'#' | b'\\'))
    {
        return None;
    }
    let (name, post) = if let Some(path) = input.strip_prefix("https://t.me/") {
        if let Some((name, post)) = path.split_once('/') {
            (name, Some(post))
        } else {
            (path, None)
        }
    } else if let Some(query) = input.strip_prefix("tg://resolve?") {
        let mut name = None;
        let mut post = None;
        for param in query.split('&') {
            let (key, val) = param.split_once('=')?;
            match key {
                "domain" if name.is_none() => name = Some(val),
                "post" if post.is_none() => post = Some(val),
                _ => return None,
            }
        }
        (name?, post)
    } else {
        return None;
    };
    let mut chars = name.bytes();
    if !(3..=32).contains(&name.len())
        || !chars.next()?.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || [
            "joinchat",
            "addstickers",
            "addlist",
            "share",
            "proxy",
            "socks",
            "iv",
            "login",
            "confirmphone",
            "setlanguage",
            "boost",
            "invoice",
            "giftcode",
            "c",
        ]
        .iter()
        .any(|x| name.eq_ignore_ascii_case(x))
    {
        return None;
    }
    match post {
        None => Some(PublicLink::Chat(name)),
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => n
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map(|id| PublicLink::Message(name, id)),
        _ => None,
    }
}

pub(super) fn resolve_link(
    runtime: &TelegramRuntime,
    request: LinkRequest,
) -> Result<Value, String> {
    let link = parse_public_link(&request.url).ok_or("Unsupported Telegram public link")?;
    let epoch = session_epoch(runtime, &request.account_id)?;
    let inner = &runtime.inner;
    let (raw, message_id, thread_id) = match link {
        PublicLink::Chat(name) => {
            let raw = td_request_scoped(
                inner,
                json!({
                    "@type":"searchPublicChat","username":name
                }),
                Duration::from_secs(5),
                Some(epoch),
            )?;
            (raw, None, None)
        }
        PublicLink::Message(name, post) => {
            let link = td_request_scoped(
                inner,
                json!({
                    "@type":"getMessageLinkInfo","url":format!("https://t.me/{name}/{post}")
                }),
                Duration::from_secs(5),
                Some(epoch),
            )?;
            if link["@type"] != "messageLinkInfo" || link["is_public"] != true {
                return Err("Telegram did not resolve a public message".into());
            }
            let message = &link["message"];
            let chat_id = json_i64(link.get("chat_id"))
                .filter(|id| *id != 0)
                .filter(|id| json_i64(message.get("chat_id")) == Some(*id))
                .ok_or("Telegram message chat is unavailable")?;
            let mid = json_i64(message.get("id"))
                .filter(|id| *id > 0)
                .ok_or("Telegram message is unavailable")?;
            let thread = thread_id_from_message(message).or_else(|| thread_id_from_message(&link));
            let raw = td_request_scoped(
                inner,
                json!({
                    "@type":"getChat","chat_id":chat_id
                }),
                Duration::from_secs(3),
                Some(epoch),
            )?;
            if json_i64(raw.get("id")) != Some(chat_id) {
                return Err("Wrong Telegram chat response".into());
            }
            (raw, Some(mid.to_string()), thread.map(|id| id.to_string()))
        }
    };
    if raw["@type"] != "chat" || json_i64(raw.get("id")).is_none_or(|id| id == 0) {
        return Err("No Telegram public chat found".into());
    }
    let mut chat = parse_chat(&raw);
    if let Some(group) = chat_supergroup_id(&raw) {
        let g = inner.lock().unwrap();
        if g.account_epoch != epoch {
            return Err("Telegram account changed".into());
        }
        apply_group_metadata(
            &mut chat,
            g.group_forums.get(&group).copied(),
            g.group_links.get(&group).copied(),
        );
    }
    Ok(json!({"chat":chat,"messageId":message_id,"threadId":thread_id}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_batch_does_not_add_latest_or_force_read() {
        let p = visible_payload(-10042, vec![111, 901], true);
        assert_eq!(p["message_ids"], json!([111, 901]));
        assert_eq!(p["force_read"], false);
        assert_eq!(p["source"]["@type"], "messageSourceForumTopicHistory");
        assert_eq!(
            visible_payload(42, vec![42], false)["source"]["@type"],
            "messageSourceChatHistory"
        );
        assert!(valid_message("0").is_err());
    }
    #[test]
    fn public_links_do_not_accept_redirects_invites_or_credentials() {
        assert_eq!(
            parse_public_link("https://t.me/example"),
            Some(PublicLink::Chat("example"))
        );
        assert_eq!(
            parse_public_link("tg://resolve?post=42&domain=example"),
            Some(PublicLink::Message("example", 42))
        );
        for url in [
            "https://t.me.evil/example",
            "https://t.me@evil/example",
            "https://t.me/%65xample",
            "https://t.me/+Invite",
            "https://t.me/example/0",
            "https://t.me/c/123/42",
            "https://t.me/example/42?comment=7",
            "tg://resolve?domain=example&domain=other",
            "tg://resolve?domain=example&start=action",
        ] {
            assert_eq!(parse_public_link(url), None);
        }
    }
    #[test]
    fn retry_rejects_paid_or_modified_messages() {
        let mut m = json!({"is_outgoing":true,"sending_state":{"@type":"messageSendingStateFailed",
            "can_retry":true,"retry_after":0,"required_paid_message_star_count":0,
            "need_another_sender":false,"need_another_reply_quote":false,"need_drop_reply":false}});
        assert!(can_retry_without_side_effects(&m));
        m["sending_state"]["required_paid_message_star_count"] = json!(1);
        assert!(!can_retry_without_side_effects(&m));
        m["sending_state"]["required_paid_message_star_count"] = json!(0);
        m["sending_state"]["need_drop_reply"] = json!(true);
        assert!(!can_retry_without_side_effects(&m));
    }
}
