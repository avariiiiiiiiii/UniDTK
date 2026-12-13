//! A message editor temporarily borrows the composer; it must not replace a draft.
use super::{ComposerTarget, Model, PendingMention};
use rune::TextEdit;
use std::collections::VecDeque;

const MAX_PARKED: usize = 32;

#[derive(Clone, Default)]
pub(super) struct ComposerDraft {
    editor: TextEdit,
    reply_to: Option<String>,
    quote: Option<(String, usize)>,
    attachment: Option<String>,
    mentions: Vec<PendingMention>,
}

impl ComposerDraft {
    pub(super) fn snapshot(editor: &TextEdit, model: &Model) -> Self {
        let mut editor = editor.clone();
        editor.cancel_composition();
        Self {
            editor,
            reply_to: model.reply_to.clone(),
            quote: model.reply_to.as_ref().and(model.reply_quote.clone()),
            attachment: model.pending_attachment.clone(),
            mentions: model.pending_mentions.clone(),
        }
    }

    pub(super) fn from_text(text: String) -> Self {
        Self {
            editor: TextEdit::new(text),
            ..Self::default()
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.editor.text
    }

    fn is_empty(&self) -> bool {
        self.editor.text.is_empty() && self.reply_to.is_none() && self.attachment.is_none()
    }

    pub(super) fn restore(self, editor: &mut TextEdit, model: &mut Model) {
        *editor = self.editor;
        model.editing = None;
        model.reply_to = self.reply_to;
        model.reply_quote = self.quote;
        model.pending_attachment = self.attachment;
        model.pending_mentions = self.mentions;
        model.mention_query = None;
        model.members.clear();
    }
}

#[derive(Default)]
pub(super) struct EditState {
    backup: Option<(ComposerTarget, ComposerDraft)>,
    parked: VecDeque<(ComposerTarget, ComposerDraft)>,
    picker_epoch: u64,
}

impl EditState {
    pub(super) fn active(&self) -> bool {
        self.backup.is_some()
    }

    pub(super) fn begin(&mut self, target: ComposerTarget, prior: impl FnOnce() -> ComposerDraft) {
        if self.backup.as_ref().is_some_and(|(key, _)| key != &target) {
            if let Some((key, draft)) = self.backup.take() {
                self.park(key, draft);
            }
        }
        if self.backup.is_none() {
            self.backup = Some((target, prior()));
        }
        self.picker_epoch = self.picker_epoch.wrapping_add(1);
    }

    pub(super) fn end(&mut self, current: Option<&ComposerTarget>) -> Option<ComposerDraft> {
        let (key, draft) = self.backup.take()?;
        if current == Some(&key) {
            Some(draft)
        } else {
            self.park(key, draft);
            None
        }
    }

    pub(super) fn park(&mut self, target: ComposerTarget, draft: ComposerDraft) {
        self.parked.retain(|(key, _)| key != &target);
        if !draft.is_empty() {
            if self.parked.len() >= MAX_PARKED {
                self.parked.pop_front();
            }
            self.parked.push_back((target, draft));
        }
    }

    pub(super) fn take(&mut self, target: &ComposerTarget) -> Option<ComposerDraft> {
        let i = self.parked.iter().position(|(key, _)| key == target)?;
        self.parked.remove(i).map(|(_, draft)| draft)
    }

    pub(super) fn picker_epoch(&self) -> u64 {
        self.picker_epoch
    }

    pub(super) fn accepts_picker(&self, epoch: u64) -> bool {
        !self.active() && self.picker_epoch == epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(account: &str, chat: &str, thread: Option<i64>) -> ComposerTarget {
        ComposerTarget {
            account: account.into(),
            chat: chat.into(),
            thread,
        }
    }

    #[test]
    fn edit_switch_keeps_first_draft_and_invalidates_old_attachment_picker() {
        let key = target("one", "chat", Some(0));
        let mut model = Model::default();
        model.reply_to = Some("reply".into());
        model.reply_quote = Some(("quoted".into(), 4));
        model.pending_attachment = Some("dummy.txt".into());
        let mut editor = TextEdit::new("unfinished draft");
        editor.set_selection(1, 4);
        let mut state = EditState::default();
        let epoch = state.picker_epoch();
        state.begin(key.clone(), || ComposerDraft::snapshot(&editor, &model));
        state.begin(key.clone(), || {
            panic!("existing draft must not be overwritten")
        });
        editor.replace_text("temporary edit");
        state
            .end(Some(&key))
            .unwrap()
            .restore(&mut editor, &mut model);
        assert_eq!(
            (&editor.text[..], editor.anchor, editor.focus),
            ("unfinished draft", 1, 4)
        );
        assert_eq!(model.reply_to.as_deref(), Some("reply"));
        assert_eq!(model.reply_quote, Some(("quoted".into(), 4)));
        assert_eq!(model.pending_attachment.as_deref(), Some("dummy.txt"));
        assert!(!state.accepts_picker(epoch));
        assert!(state.accepts_picker(state.picker_epoch()));
    }

    #[test]
    fn quote_position_is_forwarded_only_with_a_reply_target() {
        let quote = ("фрагмент".into(), 5);
        let mut message =
            super::super::send_message_args("chat", "body", Some("prev"), Some(17), vec![]);
        super::super::apply_reply_quote(&mut message, Some("prev"), Some(&quote));
        assert_eq!(message["request"]["replyQuote"], "фрагмент");
        assert_eq!(message["request"]["replyQuotePosition"], 5);
        assert_eq!(message["request"]["messageThreadId"], 17);

        let mut media =
            super::super::send_attachment_args("chat", "dummy.txt", "caption", None, None);
        super::super::apply_reply_quote(&mut media, None, Some(&quote));
        assert!(media["request"].get("replyQuote").is_none());
        assert!(media["request"].get("replyQuotePosition").is_none());
    }

    #[test]
    fn parked_draft_does_not_cross_chat_topic_or_account() {
        let key = target("one", "chat", Some(0));
        let mut state = EditState::default();
        state.begin(key.clone(), || ComposerDraft::from_text("radio".into()));
        let other = target("one", "chat", None);
        assert!(state.end(Some(&other)).is_none());
        assert!(state.take(&other).is_none());
        assert!(state.take(&target("two", "chat", Some(0))).is_none());
        assert!(state.take(&target("one", "other", Some(0))).is_none());
        assert_eq!(state.take(&key).unwrap().text(), "radio");
        assert!(state.take(&key).is_none());
    }
}
