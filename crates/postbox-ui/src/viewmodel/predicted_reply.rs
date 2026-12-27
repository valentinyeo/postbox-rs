//! PORU-95: opening an unanswered chat fills the empty composer with a predicted reply.
//!
//! An untouched prediction is never the user's draft: it is not saved, not listed in the
//! sidebar, and goes away when the chat closes. The first edit turns it into a normal draft.

use super::{FocusTarget, PostboxViewModel};
use crate::sync_bridge::SyncCommand;
use crate::timeline::{clean_slack_text_for_copy, should_hide_media_placeholder_body};
use postbox_core::predict::{ReplyPredictContext, ReplyTurn, is_generic_media_placeholder};
use postbox_core::threads::channel_message_visible;
use postbox_core::voice::TranscriptStatus;
use postbox_core::{ChatKey, Message, Provider};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_CACHED_PREDICTIONS: usize = 128;
const MAX_CONTEXT_TURNS: usize = 15;
const MAX_STYLE_SAMPLES: usize = 12;
/// Below this many samples from the open chat, other chats fill in.
const MIN_CHAT_STYLE_SAMPLES: usize = 4;
const GLOBAL_STYLE_SAMPLES: usize = 8;

/// The incoming message a prediction answers.
type PredictionKey = (ChatKey, String);

#[derive(Debug)]
struct ActivePredictedDraft {
    key: PredictionKey,
    text: String,
}

#[derive(Debug)]
pub(crate) struct PredictedReplyState {
    enabled: bool,
    cache: HashMap<PredictionKey, String>,
    /// Cache keys, oldest first.
    cache_order: VecDeque<PredictionKey>,
    /// Messages the user cleared a prediction for, or started answering by hand.
    dismissed: HashSet<PredictionKey>,
    /// Failed requests. Syncs re-check the open chat often, so without this a bad key would
    /// send a paid request on every sync. Reopening the chat tries again.
    failed: HashSet<PredictionKey>,
    active: Option<ActivePredictedDraft>,
    in_flight: Option<(PredictionKey, u64)>,
    next_request_id: u64,
}

impl PredictedReplyState {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            dismissed: HashSet::new(),
            failed: HashSet::new(),
            active: None,
            in_flight: None,
            next_request_id: 0,
        }
    }

    fn store(&mut self, key: PredictionKey, draft: String) {
        self.forget(&key);
        if self.cache_order.len() >= MAX_CACHED_PREDICTIONS
            && let Some(oldest) = self.cache_order.pop_front()
        {
            self.cache.remove(&oldest);
        }
        self.cache_order.push_back(key.clone());
        self.cache.insert(key, draft);
    }

    fn forget(&mut self, key: &PredictionKey) -> Option<String> {
        self.cache_order.retain(|cached| cached != key);
        self.cache.remove(key)
    }

    fn in_flight_for(&self, key: &PredictionKey) -> bool {
        self.in_flight.as_ref().is_some_and(|(k, _)| k == key)
    }
}

impl PostboxViewModel {
    pub fn predicted_replies_enabled(&self) -> bool {
        self.predicted.enabled
    }

    /// True while the composer holds a prediction the user has not touched. Compares the text,
    /// because dictation and media inserts write the composer without going through an edit.
    pub fn is_composer_showing_predicted_draft(&self) -> bool {
        self.predicted.active.as_ref().is_some_and(|active| {
            active.text == self.composer_text
                && self.selected_chat().is_some_and(|c| c.key == active.key.0)
        })
    }

    pub fn is_predicted_reply_loading(&self) -> bool {
        let Some(((chat, _), _)) = &self.predicted.in_flight else {
            return false;
        };
        self.composer_text.is_empty() && self.selected_chat().is_some_and(|c| &c.key == chat)
    }

    /// Fills the composer of an unanswered open chat, from the cache or with a new request.
    /// Safe to call after every refresh: it does nothing once a prediction is shown, pending,
    /// dismissed or failed.
    pub(crate) fn maybe_schedule_predicted_reply(&mut self) {
        let latest = self.latest_incoming_key();
        if self.is_composer_showing_predicted_draft() {
            let shown = self.predicted.active.as_ref().map(|a| &a.key);
            if shown == latest.as_ref() {
                return;
            }
            // The chat moved on, so the untouched prediction answers the wrong message.
            self.clear_predicted_composer();
        }
        let stale = self.predicted.in_flight.as_ref().is_some_and(|(k, _)| {
            Some(k) != latest.as_ref() && self.selected_chat().is_some_and(|c| c.key == k.0)
        });
        if stale {
            self.predicted.in_flight = None;
        }
        let Some(key) = latest else {
            return;
        };
        let (chat, msg_id) = &key;
        self.predicted
            .dismissed
            .retain(|(c, id)| c != chat || id == msg_id);
        if !self.predicted.enabled
            || !self.m4.llm_format_key_available
            || !self.composer_is_untouched()
            || self.predicted.dismissed.contains(&key)
        {
            return;
        }
        if let Some(draft) = self.predicted.cache.get(&key).cloned() {
            self.show_predicted_draft(key, draft);
            return;
        }
        if self.predicted.failed.contains(&key) || self.predicted.in_flight_for(&key) {
            return;
        }
        self.request_predicted_reply(key, None);
    }

    pub(crate) fn handle_reply_predicted(
        &mut self,
        chat: ChatKey,
        last_msg_id: String,
        request_id: u64,
        draft: String,
    ) {
        let key = (chat, last_msg_id);
        if let Some((pending, pending_id)) = &self.predicted.in_flight
            && pending == &key
        {
            // A newer request for the same message replaced this one.
            if *pending_id != request_id {
                return;
            }
            self.predicted.in_flight = None;
        }
        self.predicted.store(key.clone(), draft);
        if self.selected_chat().is_some_and(|c| c.key == key.0) {
            self.maybe_schedule_predicted_reply();
        }
    }

    /// Fails silently: a missing suggestion is not worth an error toast.
    pub(crate) fn handle_reply_predict_failed(
        &mut self,
        chat: ChatKey,
        last_msg_id: String,
        request_id: u64,
    ) {
        let request = Some(((chat, last_msg_id), request_id));
        if self.predicted.in_flight == request
            && let Some((key, _)) = self.predicted.in_flight.take()
        {
            self.predicted.failed.insert(key);
        }
    }

    /// Runs before the composer takes `next` from the user. Any real edit ends the prediction
    /// for this message, so deleting the text never brings it back.
    pub(crate) fn note_composer_edit(&mut self, next: &str) {
        if next == self.composer_text {
            return;
        }
        let Some(chat) = self.selected_chat().map(|c| c.key.clone()) else {
            return;
        };
        if let Some(active) = self.predicted.active.take_if(|a| a.key.0 == chat) {
            self.predicted.dismissed.insert(active.key);
        }
        if let Some((key, _)) = self.predicted.in_flight.take_if(|(k, _)| k.0 == chat) {
            self.predicted.dismissed.insert(key);
        }
    }

    /// The composer is about to load another chat's draft.
    pub(crate) fn reset_predicted_draft_for_chat_open(&mut self) {
        self.predicted.active = None;
        if let Some(chat) = self.selected_chat().map(|c| c.key.clone()) {
            self.predicted.failed.retain(|(c, _)| c != &chat);
        }
    }

    pub(crate) fn finish_predicted_draft_on_send(&mut self) {
        self.predicted.active = None;
    }

    /// Clears the shown prediction, or cancels the one being drafted for the open chat, until
    /// a newer message arrives.
    pub fn dismiss_predicted_draft(&mut self) -> bool {
        if self.is_composer_showing_predicted_draft() {
            if let Some(active) = self.predicted.active.take() {
                self.predicted.dismissed.insert(active.key);
            }
            self.clear_predicted_composer();
            return true;
        }
        let Some(chat) = self.selected_chat().map(|c| c.key.clone()) else {
            return false;
        };
        let cancelled = self.predicted.in_flight.take_if(|(k, _)| k.0 == chat);
        if let Some((key, _)) = cancelled {
            self.predicted.dismissed.insert(key);
            return true;
        }
        false
    }

    /// `Esc` step for the prediction. Leaves the key alone while focus is elsewhere.
    pub(crate) fn escape_predicted_draft(&mut self) -> bool {
        (self.composer_focused() || self.focus == FocusTarget::MessageList)
            && self.is_composer_showing_predicted_draft()
            && self.dismiss_predicted_draft()
    }

    /// Asks for a different reply to the latest incoming message. Never replaces text the user
    /// wrote.
    pub fn regenerate_predicted_reply(&mut self) -> bool {
        if !self.predicted.enabled || !self.m4.llm_format_key_available {
            return false;
        }
        let Some(key) = self.latest_incoming_key() else {
            return false;
        };
        let shown = self.is_composer_showing_predicted_draft();
        if !shown && !self.composer_is_untouched() {
            return false;
        }
        let mut previous = self.predicted.forget(&key);
        if shown {
            previous = Some(self.composer_text.clone());
            self.clear_predicted_composer();
        }
        self.predicted.dismissed.remove(&key);
        self.predicted.failed.remove(&key);
        self.request_predicted_reply(key, previous)
    }

    pub fn toggle_predicted_replies(&mut self) {
        let enabled = !self.predicted.enabled;
        self.predicted.enabled = enabled;
        let _ = self.store.save_predicted_replies_enabled(enabled);
        if enabled {
            self.maybe_schedule_predicted_reply();
        } else {
            if self.is_composer_showing_predicted_draft() {
                self.clear_predicted_composer();
            }
            self.predicted.in_flight = None;
        }
        let state = if enabled { "on" } else { "off" };
        self.status_notice = Some(format!("Predicted replies {state}"));
        if self.palette.open {
            self.rebuild_palette_entries();
        }
    }

    fn clear_predicted_composer(&mut self) {
        self.predicted.active = None;
        self.composer_text.clear();
        self.m5.pending_composer_selection = Some(0..0);
    }

    fn show_predicted_draft(&mut self, key: PredictionKey, draft: String) {
        if self.predicted.in_flight_for(&key) {
            self.predicted.in_flight = None;
        }
        self.composer_text = draft.clone();
        // The multi-line composer resets its caret to 0 on a new value; keep typing at the end.
        let end = draft.len();
        self.m5.pending_composer_selection = Some(end..end);
        self.predicted.active = Some(ActivePredictedDraft { key, text: draft });
    }

    fn composer_is_untouched(&self) -> bool {
        self.composer_text.is_empty()
            && self.m3.staged_attachments.is_empty()
            && self.reply_to_msg_id.is_none()
            && !self.is_dictation_active()
            && !self.m4.recording.is_active()
    }

    /// The latest message of the open chat, when it is incoming and says something.
    fn latest_incoming_key(&self) -> Option<PredictionKey> {
        let latest = self.channel_messages_newest_first().next()?;
        if latest.from_me {
            return None;
        }
        self.predictable_text(latest)?;
        Some((latest.chat.clone(), latest.msg_id.clone()))
    }

    /// Messages the main timeline shows. Replies folded into a Slack thread are answered there.
    fn channel_messages_newest_first(&self) -> impl Iterator<Item = &Message> {
        let fold = self.chat_replies_fold();
        self.messages.iter().rev().filter(move |m| {
            !m.deleted && channel_message_visible(m, &self.messages, fold, m.chat.provider)
        })
    }

    /// What a message says: its voice transcript when there is one, otherwise its body. `None`
    /// for media without words.
    fn predictable_text(&self, msg: &Message) -> Option<String> {
        let pair = (msg.chat.clone(), msg.msg_id.clone());
        if let Some(TranscriptStatus::Ready(record)) = self.m4.transcripts.get(&pair)
            && !record.raw_text.trim().is_empty()
        {
            return Some(record.raw_text.trim().to_owned());
        }
        let body = msg.body.trim();
        let is_voice = msg.media_kind.is_some_and(|kind| kind.is_voice_or_audio());
        if body.is_empty()
            || is_generic_media_placeholder(body)
            || should_hide_media_placeholder_body(msg, body)
            || (is_voice && body.starts_with("Voice message"))
        {
            return None;
        }
        Some(if msg.chat.provider == Provider::Slack {
            clean_slack_text_for_copy(body)
        } else {
            body.to_owned()
        })
    }

    fn request_predicted_reply(&mut self, key: PredictionKey, previous: Option<String>) -> bool {
        let Some(context) = self.predict_context(previous) else {
            return false;
        };
        self.predicted.next_request_id += 1;
        let request_id = self.predicted.next_request_id;
        let sent = self.emit_sync_command(SyncCommand::PredictReply {
            chat: key.0.clone(),
            last_msg_id: key.1.clone(),
            request_id,
            context,
        });
        if sent {
            self.predicted.in_flight = Some((key, request_id));
        }
        sent
    }

    fn predict_context(&self, avoid_previous: Option<String>) -> Option<ReplyPredictContext> {
        let chat = self.selected_chat()?;
        let owner_name = self.resolved_owner_name();
        let mut recent_turns: Vec<ReplyTurn> = self
            .channel_messages_newest_first()
            .filter_map(|msg| {
                let sender_name = if msg.from_me {
                    owner_name.clone()
                } else if msg.sender_name.trim().is_empty() && !chat.is_group {
                    chat.title.clone()
                } else {
                    msg.sender_name.clone()
                };
                Some(ReplyTurn {
                    from_me: msg.from_me,
                    sender_name,
                    text: self.predictable_text(msg)?,
                })
            })
            .take(MAX_CONTEXT_TURNS)
            .collect();
        recent_turns.reverse();
        Some(ReplyPredictContext {
            provider: chat.key.provider,
            chat_title: chat.title.clone(),
            is_group: chat.is_group,
            owner_name,
            recent_turns,
            style_samples: self.style_samples(&chat.key),
            avoid_previous,
        })
    }

    fn style_samples(&self, chat: &ChatKey) -> Vec<String> {
        let mut samples = self
            .store
            .list_recent_sent_messages(Some(chat), MAX_STYLE_SAMPLES)
            .unwrap_or_default();
        if samples.len() < MIN_CHAT_STYLE_SAMPLES {
            let global = self
                .store
                .list_recent_sent_messages(None, GLOBAL_STYLE_SAMPLES)
                .unwrap_or_default();
            for sample in global {
                if !samples.contains(&sample) {
                    samples.push(sample);
                }
            }
        }
        samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_bridge::SyncEvent;
    use postbox_core::{Chat, ReadStatus};
    use postbox_keymap::Keymap;
    use postbox_store::Store;

    fn ada() -> ChatKey {
        ChatKey::new(Provider::Whatsapp, "main", "ada@s.whatsapp.net")
    }

    fn bob() -> ChatKey {
        ChatKey::new(Provider::Whatsapp, "main", "bob@s.whatsapp.net")
    }

    fn message(chat: &ChatKey, msg_id: &str, minute: u32, from_me: bool, body: &str) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: msg_id.into(),
            sender_id: if from_me { "me" } else { "them" }.into(),
            sender_name: if from_me { "Sam" } else { "Ada" }.into(),
            from_me,
            ts: format!("2025-01-15T12:{minute:02}:00Z"),
            body: body.into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: vec![],
            read_status: ReadStatus::Read,
            deleted: false,
        }
    }

    fn chat(key: ChatKey, title: &str, last_msg_ts: &str) -> Chat {
        Chat {
            key,
            title: title.into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 0,
            last_msg_ts: last_msg_ts.into(),
            last_msg_preview: "preview".into(),
            avatar_hash: None,
        }
    }

    /// Bob is open and already answered. Ada waits for an answer.
    fn vm() -> PostboxViewModel {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_chat(&chat(bob(), "Bob", "2025-01-15T12:30:00Z"), 100)
            .unwrap();
        store
            .upsert_chat(&chat(ada(), "Ada", "2025-01-15T12:02:00Z"), 100)
            .unwrap();
        for msg in [
            message(&ada(), "a1", 1, true, "bin unterwegs"),
            message(&ada(), "a2", 2, false, "Wann bist du da?"),
            message(&bob(), "b1", 30, true, "shipping today"),
        ] {
            store.upsert_message(&msg).unwrap();
        }
        let mut vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(vm.selected_chat().unwrap().key, bob());
        vm.set_llm_format_key_available(true);
        vm.take_emitted_sync_commands();
        vm
    }

    fn requests(vm: &mut PostboxViewModel) -> Vec<(String, u64, ReplyPredictContext)> {
        vm.take_emitted_sync_commands()
            .into_iter()
            .filter_map(|cmd| match cmd {
                SyncCommand::PredictReply {
                    last_msg_id,
                    request_id,
                    context,
                    ..
                } => Some((last_msg_id, request_id, context)),
                _ => None,
            })
            .collect()
    }

    fn reply(vm: &mut PostboxViewModel, msg_id: &str, request_id: u64, draft: &str) {
        vm.apply_sync_event(SyncEvent::ReplyPredicted {
            chat: ada(),
            last_msg_id: msg_id.into(),
            request_id,
            draft: draft.into(),
        });
    }

    /// Ada open with the prediction "in 10 min" in the composer.
    fn vm_with_prediction() -> PostboxViewModel {
        let mut vm = vm();
        assert!(vm.select_chat_key(&ada()));
        let sent = requests(&mut vm);
        assert_eq!(sent.len(), 1);
        reply(&mut vm, "a2", sent[0].1, "in 10 min");
        assert!(vm.is_composer_showing_predicted_draft());
        vm
    }

    fn receive(vm: &mut PostboxViewModel, msg: &Message) {
        vm.store.upsert_message(msg).unwrap();
        vm.apply_sync_event(SyncEvent::MessagesUpdated {
            chat: msg.chat.clone(),
            prepended: 0,
            exhausted: false,
        });
    }

    #[test]
    fn opening_an_unanswered_chat_fills_the_composer_without_saving_a_draft() {
        let mut vm = vm();
        vm.select_chat_key(&ada());
        assert!(vm.is_predicted_reply_loading());
        let sent = requests(&mut vm);
        assert_eq!(sent.len(), 1);
        let (msg_id, request_id, context) = &sent[0];
        assert_eq!(msg_id, "a2");
        let turns: Vec<&str> = context
            .recent_turns
            .iter()
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(turns, ["bin unterwegs", "Wann bist du da?"]);
        assert_eq!(context.style_samples, ["bin unterwegs", "shipping today"]);
        assert_eq!(context.avoid_previous, None);

        reply(&mut vm, "a2", *request_id, "in 10 min");
        assert_eq!(vm.composer_text(), "in 10 min");
        assert!(!vm.is_predicted_reply_loading());
        vm.select_chat_key(&bob());
        assert_eq!(vm.composer_text(), "");
        assert!(vm.draft_for_chat(&ada()).is_none());
        assert!(vm.store.list_drafts().unwrap().is_empty());
    }

    #[test]
    fn reopening_the_chat_uses_the_cache() {
        let mut vm = vm_with_prediction();
        vm.select_chat_key(&bob());
        vm.select_chat_key(&ada());
        assert_eq!(vm.composer_text(), "in 10 min");
        assert!(vm.is_composer_showing_predicted_draft());
        assert!(requests(&mut vm).is_empty());
    }

    #[test]
    fn an_edit_makes_it_a_real_draft_and_deleting_it_stays_deleted() {
        let mut vm = vm_with_prediction();
        vm.set_composer_text("in 10 min");
        assert!(vm.is_composer_showing_predicted_draft(), "an echo");
        vm.set_composer_text("in 20 min");
        assert!(!vm.is_composer_showing_predicted_draft());
        assert_eq!(vm.draft_for_chat(&ada()).unwrap().text_body, "in 20 min");

        vm.set_composer_text("");
        vm.refresh_messages();
        assert_eq!(vm.composer_text(), "");
        assert!(requests(&mut vm).is_empty());
    }

    #[test]
    fn typing_while_the_request_runs_keeps_the_typed_text() {
        let mut vm = vm();
        vm.select_chat_key(&ada());
        let request_id = requests(&mut vm)[0].1;
        vm.set_composer_text("h");
        reply(&mut vm, "a2", request_id, "in 10 min");
        assert_eq!(vm.composer_text(), "h");
        vm.set_composer_text("");
        vm.refresh_messages();
        assert_eq!(vm.composer_text(), "");
    }

    #[test]
    fn dismissing_holds_until_a_newer_message_arrives() {
        let mut vm = vm_with_prediction();
        vm.set_focus(FocusTarget::Composer);
        vm.handle_escape();
        assert_eq!(vm.composer_text(), "");
        assert_eq!(vm.focus(), FocusTarget::Composer);
        vm.refresh_messages();
        assert!(requests(&mut vm).is_empty());
        assert!(!vm.dismiss_predicted_draft());

        receive(&mut vm, &message(&ada(), "a3", 3, false, "Hallo?"));
        assert_eq!(requests(&mut vm)[0].0, "a3");
    }

    #[test]
    fn a_newer_message_replaces_an_untouched_prediction() {
        let mut vm = vm_with_prediction();
        receive(&mut vm, &message(&ada(), "a3", 3, false, "Hallo?"));
        assert_eq!(vm.composer_text(), "");
        assert_eq!(requests(&mut vm)[0].0, "a3");
        assert!(vm.is_predicted_reply_loading());

        receive(&mut vm, &message(&ada(), "a4", 4, true, "bin da"));
        assert!(!vm.is_predicted_reply_loading());
        reply(&mut vm, "a3", 2, "gleich");
        assert_eq!(vm.composer_text(), "", "answered from another device");
    }

    #[test]
    fn answered_chats_typed_drafts_and_wordless_media_do_not_trigger() {
        let mut vm = vm();
        vm.refresh_messages();
        assert!(requests(&mut vm).is_empty(), "Bob is answered");

        receive(&mut vm, &message(&bob(), "b2", 31, false, "Sent image"));
        assert!(requests(&mut vm).is_empty(), "a picture says nothing");

        vm.set_composer_text("mine");
        receive(&mut vm, &message(&bob(), "b3", 32, false, "and?"));
        assert!(requests(&mut vm).is_empty(), "the user is typing");
        assert_eq!(vm.composer_text(), "mine");
    }

    #[test]
    fn a_failed_request_is_not_repeated_until_the_chat_is_reopened() {
        let mut vm = vm();
        vm.select_chat_key(&ada());
        let request_id = requests(&mut vm)[0].1;
        vm.apply_sync_event(SyncEvent::ReplyPredictFailed {
            chat: ada(),
            last_msg_id: "a2".into(),
            request_id,
        });
        assert!(!vm.is_predicted_reply_loading());
        assert_eq!(vm.status_notice(), None);
        vm.refresh_messages();
        assert!(requests(&mut vm).is_empty());

        vm.select_chat_key(&bob());
        vm.select_chat_key(&ada());
        assert_eq!(requests(&mut vm).len(), 1);
    }

    #[test]
    fn regenerating_skips_the_cache_and_ignores_the_older_request() {
        let mut vm = vm_with_prediction();
        assert!(vm.regenerate_predicted_reply());
        assert_eq!(vm.composer_text(), "");
        let sent = requests(&mut vm);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].2.avoid_previous.as_deref(), Some("in 10 min"));

        reply(&mut vm, "a2", sent[0].1 - 1, "late old answer");
        assert_eq!(vm.composer_text(), "");
        reply(&mut vm, "a2", sent[0].1, "gleich da");
        assert_eq!(vm.composer_text(), "gleich da");

        vm.set_composer_text("my own words");
        assert!(!vm.regenerate_predicted_reply());
        assert_eq!(vm.composer_text(), "my own words");
    }

    #[test]
    fn the_toggle_clears_restores_and_persists() {
        let mut vm = vm_with_prediction();
        vm.toggle_predicted_replies();
        assert!(!vm.predicted_replies_enabled());
        assert_eq!(vm.composer_text(), "");
        assert_eq!(vm.status_notice(), Some("Predicted replies off"));
        assert!(!vm.store.load_predicted_replies_enabled().unwrap());
        vm.refresh_messages();
        assert_eq!(vm.composer_text(), "");

        vm.toggle_predicted_replies();
        assert_eq!(vm.composer_text(), "in 10 min");
        assert!(vm.store.load_predicted_replies_enabled().unwrap());
    }

    #[test]
    fn sending_the_prediction_leaves_an_empty_composer() {
        let mut vm = vm_with_prediction();
        assert!(vm.submit_composer_message());
        assert_eq!(vm.composer_text(), "");
        assert!(!vm.is_composer_showing_predicted_draft());
        assert_eq!(vm.messages().last().unwrap().body, "in 10 min");
        assert!(requests(&mut vm).is_empty());
    }

    #[test]
    fn the_cache_drops_its_oldest_entry() {
        let mut state = PredictedReplyState::new(true);
        for i in 0..=MAX_CACHED_PREDICTIONS {
            state.store((ada(), format!("m{i}")), "x".into());
        }
        assert_eq!(state.cache.len(), MAX_CACHED_PREDICTIONS);
        assert!(!state.cache.contains_key(&(ada(), "m0".to_owned())));
    }
}
