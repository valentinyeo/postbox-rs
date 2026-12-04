//! PORU-59: hibernate a chat or a whole workspace from `Ctrl+K` until a wake time.
//!
//! A hibernated chat leaves Combined Inbox and raises no notification. Its rule wakes on its
//! own at the wake time, or early through `Wake now`.

use super::{FocusTarget, PostboxViewModel, now_epoch_secs};
use crate::palette::{
    HibernatedEntry, PaletteEntry, PaletteMode, hibernate_commands, hibernate_time_entries,
};
use postbox_core::hibernate::{HibernateRule, HibernateTarget, format_wake_time};
use postbox_core::{Chat, ChatKey, Provider, ViewTab};

impl PostboxViewModel {
    /// Seconds since the epoch for hibernation math: the test clock, or the OS clock.
    pub fn hibernate_now(&self) -> i64 {
        match self.hibernate_clock_override {
            Some((now, _)) => now,
            None => now_epoch_secs(),
        }
    }

    /// `(now_unix, tz_offset_secs)` for hibernation math: the test clock, or the OS clock
    /// and the OS local offset.
    pub fn hibernate_clock(&self) -> (i64, i32) {
        if let Some(clock) = self.hibernate_clock_override {
            return clock;
        }
        let now = now_epoch_secs();
        (now, self.store.local_tz_offset_secs(now).unwrap_or(0))
    }

    /// Pins the hibernation clock, so presets and wake times do not depend on the real day.
    #[cfg(test)]
    pub(crate) fn set_hibernate_clock(&mut self, now_unix: i64, tz_offset_secs: i32) {
        self.hibernate_clock_override = Some((now_unix, tz_offset_secs));
    }

    /// Hibernations in force, soonest wake first.
    pub fn hibernations(&self) -> &[HibernateRule] {
        &self.hibernations
    }

    pub fn show_hibernated_only(&self) -> bool {
        self.show_hibernated_only
    }

    /// The rule silencing `chat`: its own first, otherwise its workspace's.
    pub fn hibernation_for_chat(&self, chat: &ChatKey) -> Option<&HibernateRule> {
        let now = self.hibernate_now();
        let silences = |r: &&HibernateRule| r.is_active(now) && r.target.matches_chat(chat);
        self.hibernations
            .iter()
            .filter(silences)
            .find(|rule| matches!(rule.target, HibernateTarget::Chat(_)))
            .or_else(|| self.hibernations.iter().find(silences))
    }

    /// True while `chat` is hibernated, so its messages stay silent.
    pub fn is_chat_hibernated(&self, chat: &ChatKey) -> bool {
        self.hibernation_for_chat(chat).is_some()
    }

    /// The workspace rule for one account, for its dimmed rail icon.
    pub fn hibernation_for_account(
        &self,
        provider: Provider,
        account: &str,
    ) -> Option<&HibernateRule> {
        let now = self.hibernate_now();
        self.hibernations
            .iter()
            .find(|rule| rule.is_active(now) && rule.target.matches_account(provider, account))
    }

    /// The workspace rule of the account tab on screen, for its banner.
    pub fn active_view_hibernation(&self) -> Option<&HibernateRule> {
        match self.active_view.as_ref()? {
            ViewTab::Account {
                provider, account, ..
            } => self.hibernation_for_account(*provider, account),
            ViewTab::CombinedInbox => None,
        }
    }

    /// `Mon 09:00` for a rule's wake time.
    pub fn hibernation_wake_label(&self, rule: &HibernateRule) -> String {
        let (now, tz) = self.hibernate_clock();
        format_wake_time(rule.wake_at_unix, now, tz)
    }

    /// The `Ctrl+K` commands that hibernate, wake or list hibernated chats.
    pub(super) fn hibernate_palette_commands(&self) -> Vec<PaletteEntry> {
        let (now, tz) = self.hibernate_clock();
        let hibernated: Vec<HibernatedEntry> = self
            .hibernations
            .iter()
            .filter(|rule| rule.is_active(now))
            .map(|rule| HibernatedEntry {
                target: rule.target.clone(),
                label: rule.label.clone(),
                wake_label: format_wake_time(rule.wake_at_unix, now, tz),
            })
            .collect();
        hibernate_commands(
            self.selected_chat(),
            &self.accounts,
            &hibernated,
            self.show_hibernated_only,
        )
    }

    /// Rebuilds the wake-time picker rows for the typed text.
    pub(super) fn rebuild_hibernate_time_entries(&mut self) {
        let (now, tz) = self.hibernate_clock();
        self.palette.entries = hibernate_time_entries(&self.palette.query, now, tz);
        if self.palette.selected_index >= self.palette.entries.len() {
            self.palette.selected_index = 0;
        }
    }

    /// Turns the palette into the wake-time picker for `target`, opening it when closed.
    pub fn open_hibernate_picker(&mut self, target: HibernateTarget, label: String) {
        if !self.palette.open {
            self.dismiss_all_modals();
            self.palette.open = true;
        }
        self.palette.mode = PaletteMode::HibernateTime;
        self.palette.query.clear();
        self.palette.selected_index = 0;
        self.hibernate_pending = Some((target, label));
        self.focus = FocusTarget::Palette;
        self.rebuild_palette_entries();
    }

    /// The wake-time picker for the selected chat, or a notice when no chat is open.
    pub fn hibernate_selected_chat(&mut self) -> bool {
        let Some(chat) = self.selected_chat().cloned() else {
            self.status_notice = Some("Select a chat to hibernate".into());
            return false;
        };
        self.open_hibernate_picker(HibernateTarget::Chat(chat.key), chat.title);
        true
    }

    /// The wake-time picker for `key`, from the chat row's right-click menu.
    pub fn open_hibernate_picker_for_chat(&mut self, key: &ChatKey) -> bool {
        let Some(chat) = self.chat_by_key(key) else {
            return false;
        };
        self.open_hibernate_picker(HibernateTarget::Chat(chat.key), chat.title);
        true
    }

    /// Hibernates the picker's target until `wake_at_unix` and closes the palette.
    pub fn confirm_hibernation(&mut self, wake_at_unix: i64) -> bool {
        let pending = self.hibernate_pending.take();
        self.close_palette();
        let Some((target, label)) = pending else {
            return false;
        };
        self.hibernate_target(target, label, wake_at_unix)
    }

    /// Hibernates `target` until `wake_at_unix`: saves the rule, drops its chats from
    /// Combined Inbox and says until when.
    pub fn hibernate_target(
        &mut self,
        target: HibernateTarget,
        label: String,
        wake_at_unix: i64,
    ) -> bool {
        let (now, tz) = self.hibernate_clock();
        if wake_at_unix <= now {
            self.status_notice = Some("Pick a wake time in the future".into());
            return false;
        }
        let rule = HibernateRule {
            target,
            wake_at_unix,
            created_at_unix: now,
            label,
        };
        if self.store.upsert_hibernation(&rule).is_err() {
            self.status_notice = Some("Could not save the hibernation".into());
            return false;
        }
        let wake = format_wake_time(wake_at_unix, now, tz);
        self.status_notice = Some(format!("Hibernated {} until {wake}", rule.label));
        self.reload_hibernations(now);
        self.refresh_chats();
        true
    }

    fn reload_hibernations(&mut self, now_unix: i64) {
        let active = self.store.list_active_hibernations(now_unix);
        self.hibernations = active.unwrap_or_default();
    }

    /// Wakes `target` before its time and brings its chats back.
    pub fn wake_hibernation(&mut self, target: &HibernateTarget, label: &str) -> bool {
        let woke = self.store.delete_hibernation(target).unwrap_or(false);
        let now = self.hibernate_now();
        self.reload_hibernations(now);
        self.refresh_chats();
        self.status_notice = Some(if woke {
            format!("{label} is awake")
        } else {
            format!("{label} was not hibernated")
        });
        woke
    }

    /// `Wake now` from a chat row's menu: wakes the rule silencing that chat.
    pub fn wake_chat(&mut self, key: &ChatKey) -> bool {
        let Some(rule) = self.hibernation_for_chat(key).cloned() else {
            return false;
        };
        self.wake_hibernation(&rule.target, &rule.label)
    }

    /// `Wake now` from the hibernated account tab's banner.
    pub fn wake_active_view(&mut self) -> bool {
        let Some(rule) = self.active_view_hibernation().cloned() else {
            return false;
        };
        self.wake_hibernation(&rule.target, &rule.label)
    }

    /// Wakes every hibernation whose time has come and refreshes the list. Returns how many
    /// woke.
    pub fn wake_due_hibernations(&mut self) -> usize {
        let now = self.hibernate_now();
        let due: Vec<String> = self
            .hibernations
            .iter()
            .filter(|rule| !rule.is_active(now))
            .map(|rule| rule.label.clone())
            .collect();
        let pruned = self.store.prune_expired_hibernations(now).unwrap_or(0);
        self.reload_hibernations(now);
        let woke = due.len().max(pruned);
        if woke == 0 {
            return 0;
        }
        self.refresh_chats();
        self.status_notice = Some(match due.as_slice() {
            [label] => format!("{label} is awake"),
            _ => format!("{woke} hibernated chats are awake"),
        });
        woke
    }

    /// The soonest wake time the desktop timer must honor, including one already due.
    pub fn next_hibernation_wake_at(&self) -> Option<i64> {
        self.hibernations.iter().map(|r| r.wake_at_unix).min()
    }

    /// Combined Inbox drops hibernated chats; the hibernated-only view keeps nothing else.
    pub(super) fn retain_for_hibernation(&self, view: &ViewTab, chats: &mut Vec<Chat>) {
        let keep_hibernated = self.show_hibernated_only;
        if !keep_hibernated && !matches!(view, ViewTab::CombinedInbox) {
            return;
        }
        let now = self.hibernate_now();
        let active: Vec<&HibernateRule> = self
            .hibernations
            .iter()
            .filter(|rule| rule.is_active(now))
            .collect();
        chats.retain(|chat| {
            let hibernated = active.iter().any(|r| r.target.matches_chat(&chat.key));
            hibernated == keep_hibernated
        });
    }

    pub fn toggle_hibernated_only(&mut self) {
        self.show_hibernated_only = !self.show_hibernated_only;
        self.user_viewed = false;
        self.refresh_chats();
        self.observe_dictation_context();
        self.status_notice = Some(if self.show_hibernated_only {
            "Showing hibernated chats".into()
        } else {
            "Showing inbox chats".into()
        });
    }

    /// The view `select_chat_key` opens for a chat that is not on screen. A hibernated chat
    /// opens in its own account tab, since Combined Inbox hides it.
    pub(super) fn view_for_offscreen_chat(&self, key: &ChatKey) -> ViewTab {
        let account = self
            .accounts
            .iter()
            .find(|a| a.provider == key.provider && a.account_id == key.account);
        match account {
            Some(account) if self.is_chat_hibernated(key) => account.to_view_tab(),
            _ => ViewTab::CombinedInbox,
        }
    }
}
