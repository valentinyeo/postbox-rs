//! PORU-84: a send or a sync never swaps the open chat for its neighbour.
//!
//! Sending into an archived chat unarchives it, and the Hub can unarchive the open chat while
//! the user reads it. Either way the chat leaves the Archived list. The list follows it into the
//! Inbox of the same view, so the next message cannot land in whichever chat took its row.

use super::PostboxViewModel;
use crate::sync_bridge::SyncCommand;
use postbox_core::archive::{ArchiveStatus, PendingArchiveIntent};
use postbox_core::{Chat, ChatKey, Provider};

impl PostboxViewModel {
    /// Returns a plainly archived `chat` to the Inbox because the user sent into it. A chat kept
    /// archived stays archived (`main.zig:5925-5931`). The caller saves `chat`. Returns whether
    /// it unarchived.
    pub(crate) fn auto_unarchive_chat_on_send(&mut self, chat: &mut Chat, now_ms: i64) -> bool {
        if self.chat_archive_status(chat) != ArchiveStatus::Archived {
            return false;
        }
        chat.archived_local = false;
        chat.archived_remote = false;
        if chat.key.provider == Provider::Whatsapp {
            self.archive_table.return_to_inbox(&chat.key);
            if let Some(entry) = self.archive_table.get(&chat.key) {
                let _ = self.store.upsert_archive_entry(entry);
            }
            let _ = self.store.enqueue_pending_archive(
                &chat.key,
                PendingArchiveIntent::UnarchivePending,
                now_ms,
            );
            self.emit_sync_command(SyncCommand::WakeArchive);
        } else {
            self.archive_table.remove(&chat.key);
            let _ = self.store.delete_archive_entry(&chat.key);
        }
        true
    }

    /// Reloads the list after the user sent into `chat_key`. When that chat is open and now
    /// read, the unread-only lists would drop it, so those filters go and it stays open.
    pub(crate) fn refresh_chats_after_send(&mut self, chat_key: &ChatKey) {
        self.follow_open_chat_out_of_archived();
        let open_and_read = self.selected_chat().is_some_and(|c| &c.key == chat_key)
            && self
                .store
                .get_chat(chat_key)
                .ok()
                .flatten()
                .is_some_and(|c| c.unread_count == 0);
        if open_and_read {
            self.unread_only = false;
            // The Combined Inbox lists only unread chats while archived chats show inline.
            let view_key = self.active_view_key();
            if view_key == "all" && !self.show_archived_only && self.show_archived_inline() {
                self.show_archived_by_view.insert(view_key.clone(), false);
                let _ = self.store.set_view_show_archived(&view_key, false);
                self.persist_ui_settings();
            }
        }
        self.refresh_chats();
    }

    /// Leaves the Archived list when its open chat is no longer archived, so the reload keeps
    /// that chat open in the Inbox instead of opening the first archived row.
    pub(super) fn follow_open_chat_out_of_archived(&mut self) {
        let unarchived = self.show_archived_only
            && self.selected_chat().is_some_and(|open| {
                open.is_archived()
                    && self
                        .store
                        .get_chat(&open.key)
                        .ok()
                        .flatten()
                        .is_some_and(|c| !c.is_archived())
            });
        if unarchived {
            self.show_archived_only = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_bridge::SyncEvent;
    use postbox_core::Account;
    use postbox_keymap::Keymap;
    use postbox_store::Store;

    const WARRIORS: &str = "Once were warriors";

    fn key(title: &str) -> ChatKey {
        match title {
            WARRIORS => ChatKey::new(Provider::Slack, "T1", "C-warriors"),
            "Eoghan" => ChatKey::new(Provider::Whatsapp, "main", "eoghan@wa"),
            _ => ChatKey::new(Provider::Whatsapp, "main", "alice@wa"),
        }
    }

    /// Alice sits in the Inbox with `alice_unread` unread messages. "Once were warriors" (newer)
    /// and Eoghan (older) are archived, so the Archived view lists them in that order.
    fn vm_with(alice_unread: u32) -> PostboxViewModel {
        let mut store = Store::open_in_memory().unwrap();
        for (provider, account_id, label) in [
            (Provider::Whatsapp, "main", "WhatsApp"),
            (Provider::Slack, "T1", "Acme Slack"),
        ] {
            store
                .upsert_account(&Account {
                    provider,
                    account_id: account_id.into(),
                    label: label.into(),
                    state: "connected".into(),
                    sort_order: 1,
                    last_event_at: None,
                })
                .unwrap();
        }
        for (title, archived, hour) in [
            ("Alice", false, 12),
            (WARRIORS, true, 11),
            ("Eoghan", true, 10),
        ] {
            let chat = Chat {
                key: key(title),
                title: title.into(),
                is_group: false,
                archived_local: archived,
                archived_remote: false,
                pinned: false,
                unread_count: if archived { 0 } else { alice_unread },
                last_msg_ts: format!("2025-01-15T{hour}:00:00Z"),
                last_msg_preview: "hi".into(),
                avatar_hash: None,
            };
            store.upsert_chat(&chat, 100).unwrap();
        }
        PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0")
    }

    fn open_in_archived_view(mut vm: PostboxViewModel, title: &str) -> PostboxViewModel {
        vm.toggle_archived_only();
        assert!(vm.show_archived_only());
        assert_eq!(titles(&vm), [WARRIORS, "Eoghan"]);
        assert!(vm.select_chat_key(&key(title)));
        assert_eq!(open_title(&vm), title);
        vm
    }

    fn titles(vm: &PostboxViewModel) -> Vec<&str> {
        vm.chats().iter().map(|c| c.title.as_str()).collect()
    }

    fn open_title(vm: &PostboxViewModel) -> &str {
        vm.selected_chat().map_or("", |c| c.title.as_str())
    }

    fn stored(vm: &PostboxViewModel, title: &str) -> Chat {
        vm.store().get_chat(&key(title)).unwrap().unwrap()
    }

    fn is_archived(vm: &PostboxViewModel, title: &str) -> bool {
        stored(vm, title).is_archived()
    }

    fn sent_texts(vm: &PostboxViewModel, title: &str) -> Vec<String> {
        let rows = vm.store().list_outbox_for_chat(&key(title)).unwrap();
        rows.into_iter().map(|r| r.text_body).collect()
    }

    fn send(vm: &mut PostboxViewModel, text: &str) {
        vm.set_composer_text(text);
        assert!(vm.submit_composer_message());
    }

    #[test]
    fn sending_from_archived_follows_the_chat_into_the_inbox_and_keeps_it_open() {
        let mut vm = open_in_archived_view(vm_with(0), "Eoghan");

        send(&mut vm, "first");
        assert!(!is_archived(&vm, "Eoghan"));
        assert!(
            !vm.show_archived_only(),
            "the list follows Eoghan into the Inbox"
        );
        assert_eq!(open_title(&vm), "Eoghan", "never the first archived row");
        assert_eq!(titles(&vm), ["Eoghan", "Alice"]);

        send(&mut vm, "second");
        assert_eq!(open_title(&vm), "Eoghan");
        assert_eq!(sent_texts(&vm, "Eoghan").len(), 2);
        assert!(
            sent_texts(&vm, WARRIORS).is_empty(),
            "nothing lands in the neighbour"
        );
        assert!(is_archived(&vm, WARRIORS));
    }

    #[test]
    fn sending_into_a_chat_kept_archived_stays_in_the_archived_view_on_that_chat() {
        let mut vm = vm_with(0);
        vm.keep_chat_archived(&key("Eoghan"));
        let mut vm = open_in_archived_view(vm, "Eoghan");

        send(&mut vm, "still kept");
        assert!(is_archived(&vm, "Eoghan"));
        assert!(vm.is_chat_kept_archived(&key("Eoghan")));
        assert!(vm.show_archived_only());
        assert_eq!(open_title(&vm), "Eoghan");
        assert_eq!(titles(&vm), ["Eoghan", WARRIORS]);
    }

    #[test]
    fn sending_an_attachment_from_archived_follows_the_chat_into_the_inbox() {
        let dir = std::env::temp_dir().join(format!("postbox_poru84_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"meeting notes").unwrap();
        let vm = vm_with(0).with_data_dir(dir.clone());
        let mut vm = open_in_archived_view(vm, "Eoghan");

        assert_eq!(vm.stage_dropped_files(std::slice::from_ref(&file)), 1);
        assert!(vm.submit_composer_message());
        assert!(vm.staged_attachments().is_empty());
        assert!(!is_archived(&vm, "Eoghan"));
        assert!(!vm.show_archived_only());
        assert_eq!(open_title(&vm), "Eoghan");
        assert_eq!(sent_texts(&vm, "Eoghan").len(), 1);
        assert!(sent_texts(&vm, WARRIORS).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sync_that_unarchives_the_open_chat_follows_it_and_keeps_the_draft() {
        let mut vm = open_in_archived_view(vm_with(0), "Eoghan");
        vm.set_composer_text("half-written reply");

        let mut eoghan = stored(&vm, "Eoghan");
        eoghan.archived_local = false;
        eoghan.unread_count = 1;
        eoghan.last_msg_ts = "2025-01-15T13:00:00Z".into();
        vm.store_mut().upsert_chat(&eoghan, 200).unwrap();
        vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });

        assert!(!vm.show_archived_only());
        assert_eq!(open_title(&vm), "Eoghan");
        assert_eq!(vm.composer_text(), "half-written reply");
    }

    #[test]
    fn a_sync_that_unarchives_another_chat_keeps_the_archived_view() {
        let mut vm = open_in_archived_view(vm_with(0), "Eoghan");

        let mut warriors = stored(&vm, WARRIORS);
        warriors.archived_local = false;
        vm.store_mut().upsert_chat(&warriors, 200).unwrap();
        vm.apply_sync_event(SyncEvent::ChatsUpdated { reset: false });

        assert!(vm.show_archived_only());
        assert_eq!(titles(&vm), ["Eoghan"]);
        assert_eq!(open_title(&vm), "Eoghan");
    }

    #[test]
    fn an_explicit_unarchive_in_the_archived_view_stays_there() {
        let mut vm = open_in_archived_view(vm_with(0), "Eoghan");

        vm.toggle_chat_archive(&key("Eoghan"));
        assert!(!is_archived(&vm, "Eoghan"));
        assert!(vm.show_archived_only());
        assert_eq!(titles(&vm), [WARRIORS]);
        assert_eq!(vm.status_notice(), Some("Unarchived Eoghan"));
    }

    #[test]
    fn entering_the_archived_view_does_not_bounce_back_to_the_inbox() {
        let mut vm = vm_with(0);
        assert_eq!(open_title(&vm), "Alice");

        vm.toggle_archived_only();
        assert!(vm.show_archived_only());
        assert_eq!(titles(&vm), [WARRIORS, "Eoghan"]);
    }

    #[test]
    fn sending_in_the_unread_view_keeps_the_now_read_chat_open() {
        let mut vm = vm_with(2);
        vm.toggle_unread_only();
        assert_eq!(titles(&vm), ["Alice"]);
        assert!(vm.select_chat_key(&key("Alice")));
        assert_eq!(
            stored(&vm, "Alice").unread_count,
            0,
            "opening the chat read it"
        );

        send(&mut vm, "on it");
        assert!(
            !vm.unread_only(),
            "the Unread filter would have hidden the open chat"
        );
        assert_eq!(open_title(&vm), "Alice");
        send(&mut vm, "and again");
        assert_eq!(sent_texts(&vm, "Alice").len(), 2);
    }

    #[test]
    fn sending_while_archived_chats_show_inline_keeps_the_now_read_chat_open() {
        let mut vm = vm_with(2);
        vm.toggle_archived_inline();
        assert_eq!(titles(&vm), ["Alice"], "this view lists unread chats only");
        assert!(vm.select_chat_key(&key("Alice")));

        send(&mut vm, "on it");
        assert!(!vm.show_archived_inline());
        assert_eq!(open_title(&vm), "Alice");
    }
}
