//! PORU-47: `Ctrl+Z` / `Z` takes back the last archive.
//!
//! Every archive records how each chat looked just before it, so undo can put the archive
//! rule, the chat row and the WhatsApp phone state back exactly.

use super::{FocusTarget, PostboxViewModel, now_epoch_millis, now_epoch_secs};
use crate::sync_bridge::SyncCommand;
use postbox_core::archive::{ArchiveEntry, PendingArchiveIntent};
use postbox_core::{Chat, ChatKey, Provider};

/// Undo steps kept. Older archives drop off the bottom.
const MAX_ARCHIVE_UNDO: usize = 20;

/// One chat as it was just before an archive changed it.
#[derive(Debug, Clone)]
struct ChatBeforeArchive {
    key: ChatKey,
    title: String,
    archived_local: bool,
    archived_remote: bool,
    archive_entry: Option<ArchiveEntry>,
}

/// One archive action: a single chat or a whole bulk selection.
#[derive(Debug, Clone)]
pub(super) struct ArchiveUndoEntry {
    chats: Vec<ChatBeforeArchive>,
    /// The chat that was open when the archive ran. Undo opens it again.
    selected_key: ChatKey,
    was_composer_focused: bool,
}

impl PostboxViewModel {
    pub fn can_undo_archive(&self) -> bool {
        !self.archive_undo_stack.is_empty()
    }

    /// Changes on every archive and every undo, so the shell can tell its composer state is
    /// stale.
    pub fn archive_undo_depth(&self) -> usize {
        self.archive_undo_stack.len()
    }

    /// Records `chats` before an archive changes them.
    pub(super) fn record_archive_undo(&mut self, chats: &[Chat]) {
        let Some(first) = chats.first() else {
            return;
        };
        let selected = self.selected_chat().unwrap_or(first);
        let entry = ArchiveUndoEntry {
            chats: chats
                .iter()
                .map(|chat| ChatBeforeArchive {
                    key: chat.key.clone(),
                    title: chat.title.clone(),
                    archived_local: chat.archived_local,
                    archived_remote: chat.archived_remote,
                    archive_entry: self.archive_table.get(&chat.key).cloned(),
                })
                .collect(),
            selected_key: selected.key.clone(),
            was_composer_focused: self.focus == FocusTarget::Composer,
        };
        if self.archive_undo_stack.len() >= MAX_ARCHIVE_UNDO {
            self.archive_undo_stack.remove(0);
        }
        self.archive_undo_stack.push(entry);
    }

    /// Takes back the newest archive: the chats return to where they were and the chat that
    /// was open then opens again. Returns `false` when there is nothing to undo.
    pub fn undo_archive(&mut self) -> bool {
        let Some(entry) = self.archive_undo_stack.pop() else {
            self.status_notice = Some("Nothing to undo".into());
            return false;
        };
        let mut wake_wa = false;
        for chat in &entry.chats {
            wake_wa |= self.restore_chat_before_archive(chat);
        }
        if wake_wa {
            self.emit_sync_command(SyncCommand::WakeArchive);
        }

        self.refresh_chats();
        self.select_chat_key(&entry.selected_key);
        if entry.was_composer_focused {
            self.focus = FocusTarget::Composer;
        }
        self.status_notice = Some(match entry.chats.as_slice() {
            [chat] => format!("Restored {}", chat.title),
            chats => format!("Restored {} chats", chats.len()),
        });
        true
    }

    /// Puts one chat back. Returns `true` when WhatsApp must unarchive it on the phone too.
    fn restore_chat_before_archive(&mut self, before: &ChatBeforeArchive) -> bool {
        let key = &before.key;
        let was_archived = before.archived_local || before.archived_remote;
        // The archive queued `ArchivePending` for the phone; a chat that was in the inbox has
        // to be unarchived there again.
        let unarchive_on_phone = key.provider == Provider::Whatsapp && !was_archived;
        match &before.archive_entry {
            Some(entry) => {
                self.archive_table.restore(entry.clone());
                let _ = self.store.upsert_archive_entry(entry);
            }
            // Until the Hub confirms the unarchive, the phone may still report the chat as
            // archived: mark it returned, as a manual unarchive does.
            None if unarchive_on_phone => {
                self.archive_table.return_to_inbox(key);
                if let Some(entry) = self.archive_table.get(key) {
                    let _ = self.store.upsert_archive_entry(entry);
                }
            }
            None => {
                self.archive_table.remove(key);
                let _ = self.store.delete_archive_entry(key);
            }
        }
        if unarchive_on_phone {
            let _ = self.store.enqueue_pending_archive(
                key,
                PendingArchiveIntent::UnarchivePending,
                now_epoch_millis(),
            );
        }
        if let Ok(Some(mut chat)) = self.store.get_chat(key) {
            chat.archived_local = before.archived_local;
            chat.archived_remote = before.archived_remote;
            let _ = self.store.upsert_chat(&chat, now_epoch_secs());
        }
        unarchive_on_phone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_core::{Account, Message, ReadStatus};
    use postbox_keymap::Keymap;
    use postbox_store::Store;

    const TITLES: [&str; 4] = ["Alice", "Bob", "Carol", "Dan"];

    fn key(title: &str) -> ChatKey {
        let name = title.to_ascii_lowercase();
        if matches!(title, "Bob" | "Dan") {
            ChatKey::new(Provider::Slack, "T1", format!("C-{name}"))
        } else {
            ChatKey::new(Provider::Whatsapp, "main", format!("{name}@wa"))
        }
    }

    /// Four inbox chats, newest first: Alice (WhatsApp), Bob (Slack), Carol (WhatsApp),
    /// Dan (Slack). The first row is open.
    fn four_chat_vm() -> PostboxViewModel {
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
        for (row, title) in TITLES.into_iter().enumerate() {
            let chat = Chat {
                key: key(title),
                title: title.into(),
                is_group: false,
                archived_local: false,
                archived_remote: false,
                pinned: false,
                unread_count: 0,
                last_msg_ts: format!("2025-01-15T{:02}:00:00Z", 12 - row),
                last_msg_preview: "hi".into(),
                avatar_hash: None,
            };
            store.upsert_chat(&chat, 100).unwrap();
            store
                .upsert_message(&Message {
                    chat: chat.key.clone(),
                    msg_id: format!("{title}-1"),
                    sender_id: "u1".into(),
                    sender_name: title.into(),
                    from_me: false,
                    ts: chat.last_msg_ts.clone(),
                    body: format!("Hello from {title}"),
                    reply_to_id: None,
                    reply_broadcast: false,
                    media_kind: None,
                    mime_type: None,
                    filename: None,
                    file_size: None,
                    reactions: vec![],
                    read_status: ReadStatus::Read,
                    deleted: false,
                })
                .unwrap();
        }
        let vm = PostboxViewModel::new(store, Keymap::postbox_defaults(), "0.1.0");
        assert_eq!(titles(&vm), TITLES);
        vm
    }

    fn titles(vm: &PostboxViewModel) -> Vec<&str> {
        vm.chats().iter().map(|c| c.title.as_str()).collect()
    }

    fn open_title(vm: &PostboxViewModel) -> &str {
        vm.selected_chat().map_or("", |c| c.title.as_str())
    }

    fn pending_intent(vm: &PostboxViewModel, title: &str) -> Option<PendingArchiveIntent> {
        let rows = vm.store().list_ready_pending_archives(i64::MAX).unwrap();
        let row = rows.into_iter().find(|row| row.chat == key(title))?;
        Some(row.intent)
    }

    #[test]
    fn archiving_a_middle_row_opens_the_next_chat_down_not_the_first() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(1));
        vm.take_scroll_to_latest_pending();

        vm.archive_selected();
        assert_eq!(titles(&vm), ["Alice", "Carol", "Dan"]);
        assert_eq!(open_title(&vm), "Carol");
        assert_eq!(vm.selected_chat_idx(), Some(1));
        assert_eq!(vm.status_notice(), Some("Archived Bob"));
        assert!(vm.take_scroll_to_latest_pending());
        assert!(vm.messages().iter().all(|m| m.chat == key("Carol")));
        assert_eq!(
            vm.store().get_view_selected_chat("all").unwrap(),
            Some(key("Carol")),
            "a restart reopens the chat the archive moved to"
        );

        vm.keep_archived_selected();
        assert_eq!(titles(&vm), ["Alice", "Dan"]);
        assert_eq!(open_title(&vm), "Dan");
    }

    #[test]
    fn archiving_the_last_row_opens_the_new_last_row() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(3));

        vm.archive_selected();
        assert_eq!(titles(&vm), ["Alice", "Bob", "Carol"]);
        assert_eq!(open_title(&vm), "Carol");
    }

    #[test]
    fn bulk_archiving_rows_one_and_two_opens_the_next_remaining_chat_down() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(1));
        vm.bulk_selected = [key("Bob"), key("Carol")].into();

        vm.archive_selected();
        assert_eq!(titles(&vm), ["Alice", "Dan"]);
        assert_eq!(open_title(&vm), "Dan");
        assert_eq!(vm.status_notice(), Some("Archived 2 chats"));
    }

    #[test]
    fn archiving_another_chat_from_its_menu_keeps_the_open_chat() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(2));

        vm.toggle_chat_archive(&key("Alice"));
        assert_eq!(titles(&vm), ["Bob", "Carol", "Dan"]);
        assert_eq!(open_title(&vm), "Carol");

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), TITLES);
        assert_eq!(open_title(&vm), "Carol");
    }

    #[test]
    fn undo_restores_a_whatsapp_archive_with_its_draft_and_unarchives_it_on_the_phone() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(2));
        vm.set_focus(FocusTarget::Composer);
        vm.set_composer_text("half-written reply");
        assert!(!vm.can_undo_archive());

        vm.archive_selected();
        assert_eq!(open_title(&vm), "Dan");
        assert_eq!(vm.composer_text(), "");
        assert_eq!(vm.focus(), FocusTarget::Composer);
        assert_eq!(
            pending_intent(&vm, "Carol"),
            Some(PendingArchiveIntent::ArchivePending)
        );
        assert!(vm.can_undo_archive());
        vm.take_emitted_sync_commands();

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), TITLES);
        assert_eq!(open_title(&vm), "Carol");
        assert_eq!(vm.composer_text(), "half-written reply");
        assert_eq!(vm.focus(), FocusTarget::Composer);
        assert_eq!(vm.status_notice(), Some("Restored Carol"));
        assert!(!vm.can_undo_archive());
        let carol = vm.store().get_chat(&key("Carol")).unwrap().unwrap();
        assert!(!carol.is_archived());
        assert!(!vm.archive_table().is_archived(&key("Carol"), true));
        assert_eq!(
            pending_intent(&vm, "Carol"),
            Some(PendingArchiveIntent::UnarchivePending)
        );
        assert!(
            vm.take_emitted_sync_commands()
                .contains(&SyncCommand::WakeArchive)
        );
        assert!(!vm.undo_archive(), "the stack is empty again");
        assert_eq!(vm.status_notice(), Some("Nothing to undo"));
    }

    #[test]
    fn undo_takes_back_archive_forever_on_slack_without_touching_the_phone() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(1));

        vm.keep_archived_selected();
        assert!(vm.archive_table().is_kept(&key("Bob")));
        assert_eq!(open_title(&vm), "Carol");

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), TITLES);
        assert_eq!(open_title(&vm), "Bob");
        assert!(vm.archive_table().get(&key("Bob")).is_none());
        assert_eq!(vm.store().load_archive_table().unwrap().len(), 0);
        assert_eq!(pending_intent(&vm, "Bob"), None);
    }

    #[test]
    fn undo_restores_a_bulk_archive_in_one_step() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(1));
        vm.bulk_selected = [key("Bob"), key("Carol")].into();
        vm.archive_selected();
        assert_eq!(titles(&vm), ["Alice", "Dan"]);

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), TITLES);
        assert_eq!(open_title(&vm), "Bob");
        assert_eq!(vm.status_notice(), Some("Restored 2 chats"));
        assert_eq!(
            pending_intent(&vm, "Carol"),
            Some(PendingArchiveIntent::UnarchivePending)
        );
        assert_eq!(pending_intent(&vm, "Bob"), None);
    }

    #[test]
    fn consecutive_archives_undo_newest_first() {
        let mut vm = four_chat_vm();
        assert!(vm.select_chat_index(0));
        vm.archive_selected();
        vm.archive_selected();
        assert_eq!(titles(&vm), ["Carol", "Dan"]);
        assert_eq!(open_title(&vm), "Carol");

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), ["Bob", "Carol", "Dan"]);
        assert_eq!(open_title(&vm), "Bob");
        assert_eq!(vm.status_notice(), Some("Restored Bob"));

        assert!(vm.undo_archive());
        assert_eq!(titles(&vm), TITLES);
        assert_eq!(open_title(&vm), "Alice");
        assert_eq!(vm.status_notice(), Some("Restored Alice"));
        assert!(!vm.can_undo_archive());
    }

    #[test]
    fn unarchiving_records_no_undo_step_and_the_stack_is_capped() {
        let mut vm = four_chat_vm();
        let alice = key("Alice");
        vm.toggle_chat_archive(&alice);
        vm.toggle_chat_archive(&alice);
        assert_eq!(vm.status_notice(), Some("Unarchived Alice"));
        assert_eq!(
            vm.archive_undo_depth(),
            1,
            "unarchiving records no undo step"
        );

        for _ in 0..MAX_ARCHIVE_UNDO {
            vm.toggle_chat_archive(&alice);
            vm.toggle_chat_archive(&alice);
        }
        assert_eq!(vm.archive_undo_depth(), MAX_ARCHIVE_UNDO);
    }
}
