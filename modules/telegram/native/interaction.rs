//! Single-route privileges, delayed visible-only read receipts, and native navigation.
use super::*;

#[derive(Default)]
pub(super) struct Interaction {
    sequence: u64,
    target: Option<String>,
    properties: Option<Value>,
    seen: HashSet<String>,
    submitted: HashSet<String>,
    reading: bool,
    jump_after_load: Option<String>,
    pub(super) checking: bool,
}

impl Interaction {
    #[cfg(test)]
    pub(super) fn fixture_rights(&mut self, message_id: &str, properties: Value) {
        self.target = Some(message_id.into());
        self.checking = false;
        self.properties = Some(properties);
    }

    pub(super) fn reset(&mut self) {
        let sequence = self.sequence.wrapping_add(1);
        *self = Self {
            sequence,
            ..Self::default()
        };
    }
    pub(super) fn may(&self, id: &str, action: &str) -> bool {
        self.target.as_deref() == Some(id)
            && self.properties.as_ref().is_some_and(|p| p[action] == true)
    }
}

/// Read marks in Telegram are cumulative. A row ten messages down must not
/// mark nine unseen messages above it, including an unseen previous page.
fn readable_prefix(m: &Model, seen: &HashSet<String>, submitted: &HashSet<String>) -> Vec<String> {
    let Some(chat) = m.open_chat.as_deref().and_then(|id| m.find_chat(id)) else {
        return vec![];
    };
    if chat.unread == 0 {
        return vec![];
    }
    let last = chat
        .last_read_inbox_id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(0);
    let unread: Vec<_> = m
        .messages
        .iter()
        .filter(|msg| !msg.outgoing && msg.id.parse::<u64>().is_ok_and(|id| id > last))
        .collect();
    // If our loaded window already crosses `last` (or starts at the beginning of a never-read
    // chat), there is no unloaded page of older unread messages — deleted/service items must
    // not trap the counter forever.
    let first_id = m
        .messages
        .first()
        .and_then(|msg| msg.id.parse::<u64>().ok());
    let no_missing_older_gap = if last > 0 {
        first_id.is_some_and(|first| first <= last)
    } else {
        !m.has_more_older
    };
    if !no_missing_older_gap && unread.len() < chat.unread as usize {
        return vec![];
    }
    unread
        .into_iter()
        .take_while(|msg| seen.contains(&msg.id) || submitted.contains(&msg.id))
        .filter(|msg| !submitted.contains(&msg.id))
        .take(100)
        .map(|msg| msg.id.clone())
        .collect()
}

/// True when a chat displays an unread badge/marker even though every loaded message is
/// already at or below `last_read_inbox_id` (or outgoing), e.g. deleted unread message or
/// manual `is_marked_unread`.
fn is_phantom_unread_open(m: &Model) -> Option<String> {
    let chat_id = m.open_chat.as_deref()?;
    let chat = m.find_chat(chat_id)?;
    if chat.is_forum || m.loading_messages || m.detached_history || m.messages.is_empty() {
        return None;
    }
    if chat.is_marked_unread && chat.unread == 0 {
        return Some(chat_id.to_string());
    }
    if chat.unread == 0 {
        return None;
    }
    let last = chat
        .last_read_inbox_id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())?;
    let has_unread_incoming = m
        .messages
        .iter()
        .any(|msg| !msg.outgoing && msg.id.parse::<u64>().is_ok_and(|id| id > last));
    if has_unread_incoming {
        return None;
    }
    let newest_loaded = m
        .messages
        .last()
        .and_then(|msg| msg.id.parse::<u64>().ok())?;
    let latest_chat = chat
        .last_message_id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(newest_loaded);
    (newest_loaded >= latest_chat).then(|| chat_id.to_string())
}

fn quote_from(
    text: &str,
    bytes: std::ops::Range<usize>,
    expected: &str,
) -> Option<(String, usize)> {
    let fragment = text.get(bytes.clone())?;
    if fragment != expected || fragment.trim().is_empty() || fragment.encode_utf16().count() > 1024
    {
        return None;
    }
    Some((fragment.into(), text[..bytes.start].encode_utf16().count()))
}

impl Telegram {
    pub(super) fn may_read(&self, m: &Model) -> bool {
        !self.pending_close.get()
            && self.ui_open_sent.get() == Some(true)
            && m.authorized
            && !m.active_account_id.is_empty()
            && m.open_chat.is_some()
            && m.allows_chat_wide_auto_read()
            && !m.loading_messages
            && !m.initial_history_failed
            && !m.show_in_chat_search
            && !m.show_settings
            && !m.show_accounts
            && m.confirm.is_none()
            && m.menu_for.is_none()
            && m.chat_menu_for.is_none()
            && m.forward_for.is_none()
            && self.player.is_none()
            && m.lightbox.is_none()
            && m.mention_query.is_none()
            && m.open_chat
                .as_deref()
                .and_then(|id| m.find_chat(id))
                .is_some_and(|chat| !chat.is_forum && (chat.unread > 0 || chat.is_marked_unread))
    }

    pub(super) fn flush_visible_reads(&mut self, now: Instant, act: &mut Act<'_>) {
        let phantom_chat = {
            let m = self.model.borrow();
            if self.may_read(&m) {
                is_phantom_unread_open(&m)
            } else {
                None
            }
        };
        if let Some(chat_id) = phantom_chat {
            if act.can_report_visibility() {
                self.mark_read_if_needed(&chat_id, true, act);
                act.redraw();
                return;
            }
        }
        if self.reads.wake(now).is_none()
            && (self.interaction.reading || self.interaction.seen.is_empty())
        {
            return;
        }
        let eligible = self.may_read(&self.model.borrow()) && act.can_report_visibility();
        let ready = self.reads.take_ready(self.view_request, eligible, now);
        if !eligible {
            self.interaction.seen.clear();
            return;
        }
        self.interaction.seen.extend(ready);
        if self.interaction.reading {
            return;
        }
        let (account, chat, ids) = {
            let m = self.model.borrow();
            let ids = readable_prefix(&m, &self.interaction.seen, &self.interaction.submitted);
            let Some(chat) = m.open_chat.clone() else {
                return;
            };
            (m.active_account_id.clone(), chat, ids)
        };
        if ids.is_empty() {
            return;
        }
        let route = self.view_request;
        self.interaction.reading = true;
        act.call_within::<Telegram>(
            "telegram_view_visible",
            req(json!({"accountId":account,"chatId":chat,"messageIds":ids})),
            READ_WAIT,
            move |t, result, act| {
                if t.view_request != route {
                    return;
                }
                t.interaction.reading = false;
                for id in &ids {
                    t.interaction.seen.remove(id);
                }
                if result.is_ok() {
                    t.interaction.submitted.extend(ids);
                }
                // Never promote this to a chat-wide read, including on an RPC failure.
                if !t.interaction.seen.is_empty() {
                    act.redraw();
                }
            },
        );
    }

    pub(super) fn place_initial_history(&mut self, act: &mut Act<'_>) {
        if let Some(id) = self.interaction.jump_after_load.take() {
            self.jump_to_message(id, act);
            return;
        }
        let key = {
            let mut m = self.model.borrow_mut();
            m.first_unread = m.initial_unread();
            m.first_unread
                .as_deref()
                .and_then(|id| m.message(id))
                .map(model::Message::timeline_row_key)
        };
        if let Some(key) = key {
            act.tx
                .scroll_center_in_instant("telegram-thread-scroll", key);
        } else {
            act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
        }
    }

    pub(super) fn open_message_menu(
        &mut self,
        id: &str,
        point: rune::PointerEvent,
        act: &mut Act<'_>,
    ) {
        self.dismiss_accounts(act);
        self.dismiss_chat_menu(act);
        self.dismiss_forward(act);
        self.menu_anchor.capture(point, act.tx, Some(id));
        {
            let mut m = self.model.borrow_mut();
            m.forward_for = None;
            m.chat_menu_for = None;
            m.show_accounts = false;
            m.menu_for = Some(id.to_string());
        }
        self.last_menu_id = Some(id.to_string());
        self.request_message_actions(id.to_owned(), false, act);
        let target = self.message_menu_rect();
        let origin = unidtk_shell::surface::project_origin(self.menu_anchor.point_origin(20.0), target);
        act.open_popup("tg-message-menu", target, origin, 10.0, 12.0);
        act.redraw();
    }

    pub(super) fn request_message_actions(&mut self, id: String, edit: bool, act: &mut Act<'_>) {
        self.interaction.sequence = self.interaction.sequence.wrapping_add(1);
        let seq = self.interaction.sequence;
        self.interaction.target = Some(id.clone());
        self.interaction.properties = None;
        self.interaction.checking = false;
        let (account, chat) = {
            let m = self.model.borrow();
            let Some(chat) = m.open_chat.clone() else {
                return;
            };
            if !m.authorized || m.active_account_id.is_empty() || m.message(&id).is_none() {
                return;
            }
            (m.active_account_id.clone(), chat)
        };
        self.interaction.checking = true;
        let route = self.view_request;
        act.call_within::<Telegram>(
            "telegram_message_actions",
            req(json!({"accountId":account,"chatId":chat,"messageId":id})),
            READ_WAIT,
            move |t, result, act| {
                if t.interaction.sequence != seq
                    || !t.same_message_context(route, &account, &chat, &id)
                {
                    return;
                }
                t.interaction.checking = false;
                if !edit && t.model.borrow().menu_for.as_deref() != Some(&id) {
                    return;
                }
                t.interaction.properties = result.ok();
                if !edit && t.model.borrow().menu_for.as_deref() == Some(&id) {
                    let target = t.message_menu_rect();
                    let origin = unidtk_shell::surface::project_origin(t.menu_anchor.point_origin(20.0), target);
                    act.open_popup("tg-message-menu", target, origin, 10.0, 12.0);
                }
                if edit && t.draft.text.is_empty() && t.model.borrow().editing.is_none() {
                    if t.interaction.may(&id, "can_be_edited") {
                        t.edit_message(id, act);
                    } else {
                        act.toast("Редактирование недоступно");
                    }
                }
                act.redraw();
            },
        );
    }

    pub(super) fn same_message_context(
        &self,
        route: u64,
        account: &str,
        chat: &str,
        id: &str,
    ) -> bool {
        let m = self.model.borrow();
        self.view_request == route
            && !self.pending_close.get()
            && m.authorized
            && m.active_account_id == account
            && m.open_chat.as_deref() == Some(chat)
            && m.message(id).is_some()
            && !m.show_topics
    }

    pub(super) fn can_copy_message(&self, m: &Model, msg: &model::Message) -> bool {
        let protected = m
            .open_chat
            .as_deref()
            .and_then(|cid| m.find_chat(cid))
            .is_none_or(|c| c.protected);
        !protected
            && msg.can_save
            && !msg.text.is_empty()
            && (m.revealed_spoilers.contains(&msg.id)
                || !msg
                    .entities
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|e| e["kind"] == "spoiler"))
            && (self.interaction.properties.is_none()
                || self.interaction.may(&msg.id, "can_be_copied"))
    }

    pub(super) fn quote_for(&self, m: &Model, id: &str) -> Option<(String, usize)> {
        let msg = m.message(id)?;
        if !self.can_copy_message(m, msg) {
            return None;
        }
        quote_from(
            &msg.text,
            self.menu_anchor.selected_range_for(id)?,
            self.menu_anchor.selected_for(id)?,
        )
    }

    pub(super) fn confirm_delete(&mut self, id: String, revoke: bool, act: &mut Act<'_>) {
        let permission = if revoke {
            "can_be_deleted_for_all_users"
        } else {
            "can_be_deleted_only_for_self"
        };
        if !self.interaction.may(&id, permission) {
            return;
        }
        if self.model.borrow().menu_for.as_deref() != Some(&id) {
            return;
        }
        let menu_frame = self.message_menu_rect();
        let confirm = {
            let m = self.model.borrow();
            let Some(chat_id) = m.open_chat.clone() else {
                return;
            };
            ConfirmAction::Delete {
                account: m.active_account_id.clone(),
                chat_id,
                message: id,
                route: self.view_request,
                revoke,
            }
        };
        self.dismiss_message_menu(act);
        self.model.borrow_mut().confirm = Some(confirm.clone());
        self.last_confirm = Some(confirm);
        let target = crate::CONFIRM_RECT;
        let origin = unidtk_shell::surface::project_origin(menu_frame, target);
        act.open_popup("tg-confirm", target, origin, 9.0, 12.0);
        act.redraw();
    }

    pub(super) fn confirm_forward(&mut self, id: String, to: String, act: &mut Act<'_>) {
        if !self.interaction.may(&id, "can_be_forwarded") {
            return;
        }
        if self.model.borrow().forward_for.as_deref() != Some(&id) {
            return;
        }
        let confirm = {
            let m = self.model.borrow();
            let Some(chat_id) = m.open_chat.clone() else {
                return;
            };
            let Some(recipient) = m.find_chat(&to) else {
                return;
            };
            ConfirmAction::Forward {
                account: m.active_account_id.clone(),
                chat_id,
                message: id,
                route: self.view_request,
                to,
                title: m.display_chat_title(recipient).to_owned(),
            }
        };
        self.dismiss_forward(act);
        self.model.borrow_mut().confirm = Some(confirm.clone());
        self.last_confirm = Some(confirm);
        let target = crate::CONFIRM_RECT;
        let origin = unidtk_shell::surface::project_origin(crate::FORWARD_RECT, target);
        act.open_popup("tg-confirm", target, origin, 9.0, 12.0);
        act.redraw();
    }

    pub(super) fn retry_failed(&mut self, id: String, act: &mut Act<'_>) {
        if self.busy || self.sending {
            return;
        }
        let (account, chat) = {
            let m = self.model.borrow();
            if !m.message(&id).is_some_and(|msg| {
                msg.outgoing && msg.can_retry && msg.sending_state.as_deref() == Some("failed")
            }) {
                return;
            }
            let Some(chat) = m.open_chat.clone() else {
                return;
            };
            (m.active_account_id.clone(), chat)
        };
        self.dismiss_message_menu(act);
        let route = self.view_request;
        self.busy = true;
        act.call_within::<Telegram>(
            "telegram_retry_message",
            req(json!({"accountId":account,"chatId":chat,"messageId":id})),
            SEND_WAIT,
            move |t, result, act| {
                t.busy = false;
                if !t.same_message_context(route, &account, &chat, &id) {
                    return;
                }
                let mut m = t.model.borrow_mut();
                match result {
                    Ok(message) => {
                        m.replace_message(&id, &message);
                        m.error = None;
                    }
                    Err(_) => m.error = Some("Не удалось повторить отправку".into()),
                }
                act.redraw();
            },
        );
    }

    pub(super) fn resolve_native_link(&mut self, url: &str, act: &mut Act<'_>) {
        let account = self.model.borrow().active_account_id.clone();
        if account.is_empty() || self.pending_close.get() {
            return;
        }
        self.jump_seq = self.jump_seq.wrapping_add(1);
        let seq = self.jump_seq;
        let route = self.view_request;
        act.call_within::<Telegram>(
            "telegram_resolve_link",
            req(json!({"accountId":account,"url":url})),
            READ_WAIT,
            move |t, result, act| {
                if t.jump_seq != seq
                    || t.view_request != route
                    || t.pending_close.get()
                    || t.model.borrow().active_account_id != account
                {
                    return;
                }
                let Some((chat, value)) = result
                    .ok()
                    .and_then(|v| model::chat_of(&v["chat"]).map(|c| (c, v)))
                else {
                    act.toast("Не удалось открыть ссылку в Telegram");
                    return;
                };
                let thread = value["threadId"]
                    .as_str()
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|&id| id > 0);
                let message = value["messageId"].as_str().map(str::to_string);
                if t.model.borrow().find_chat(&chat.id).is_none() {
                    t.model.borrow_mut().server_chats.push(chat.clone());
                }
                if message.is_none() && thread.is_none() {
                    t.open_chat(chat.id, chat.title, act);
                    return;
                }
                if t.model.borrow().open_chat.as_deref() == Some(&chat.id)
                    && t.model.borrow().open_thread_id == thread
                    && !t.model.borrow().show_topics
                {
                    if let Some(message) = message {
                        t.jump_to_message(message, act);
                    }
                } else {
                    t.open_thread_inner(chat.id, chat.title, thread, None, READ_WAIT, false, act);
                    t.interaction.jump_after_load = message;
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_receipts_stop_before_any_unseen_gap_and_missing_page() {
        let mut m = Model::default();
        m.take_chats(&json!([{"id":"12","lastReadInboxMessageId":"9","unreadCount":2}]));
        m.open_chat = Some("12".into());
        m.chats[0].unread = 2;
        m.take_messages(
            &json!([{"id":"10","from":"p"},{"id":"11","from":"me"},{"id":"12","from":"p"}]),
        );
        let later = HashSet::from(["12".to_owned()]);
        assert!(readable_prefix(&m, &later, &HashSet::new()).is_empty());
        assert_eq!(
            readable_prefix(&m, &later, &HashSet::from(["10".into()])),
            ["12"]
        );
        m.chats[0].unread = 4;
        assert!(readable_prefix(&m, &later, &HashSet::from(["10".into()])).is_empty());

        // When history reaches across last_read_inbox_id (deleted/service items left unread > len),
        // there is no unloaded gap so seen messages still mark read.
        m.take_messages(&json!([{"id":"8","from":"p"},{"id":"9","from":"p"},{"id":"10","from":"p"},{"id":"12","from":"p"}]));
        assert_eq!(
            readable_prefix(&m, &later, &HashSet::from(["10".into()])),
            ["12"]
        );

        // A never-read chat (lastReadInboxMessageId absent) with full short history also marks read.
        let mut fresh = Model::default();
        fresh.take_chats(&json!([{"id":"20","unread":1}]));
        fresh.open_chat = Some("20".into());
        fresh.take_messages(&json!([{"id":"5","from":"p"}]));
        assert_eq!(
            readable_prefix(&fresh, &HashSet::from(["5".into()]), &HashSet::new()),
            ["5"]
        );

        // Phantom unread (unread > 0 with zero incoming messages above lastReadInboxMessageId).
        let mut phantom = Model::default();
        phantom.take_chats(&json!([{"id":"30","unread":2,"lastMessageId":"9","lastReadInboxMessageId":"9"}]));
        phantom.open_chat = Some("30".into());
        phantom.take_messages(&json!([{"id":"8","from":"p"},{"id":"9","from":"me"}]));
        assert_eq!(is_phantom_unread_open(&phantom).as_deref(), Some("30"));
    }
    #[test]
    fn quote_position_is_utf16_and_never_uses_changed_text() {
        assert_eq!(
            quote_from("A🐈тигр", 5..13, "тигр"),
            Some(("тигр".into(), 3))
        );
        assert!(quote_from("A🐈тигр", 2..13, "тигр").is_none());
        assert!(quote_from("A🐈тигр", 5..13, "рыба").is_none());
    }
    #[test]
    fn contextual_permissions_are_not_reused_for_another_message_or_route() {
        let mut i = Interaction {
            target: Some("11".into()),
            properties: Some(json!({"can_be_deleted_for_all_users":true})),
            ..Interaction::default()
        };
        assert!(!i.may("12", "can_be_deleted_for_all_users"));
        assert!(!i.may("11", "can_be_edited"));
        assert!(i.may("11", "can_be_deleted_for_all_users"));
        i.reset();
        assert!(!i.may("11", "can_be_deleted_for_all_users"));
    }
}
