# Chat switching and composer

The sidebar lists every chat across WhatsApp, Slack, Telegram and Signal, grouped by the view rail on the left edge. Clicking a row, pressing a slot number, or picking a result in `Ctrl+K` opens that chat, and the composer takes focus with the caret at the end of the draft the user left there. Files dropped on the window stage as attachment pills, and the plus menu opens the emoji and GIF pickers, the attachment picker, and the timeline view toggle.

## Sub-features

- **CV-1 Sidebar row click** opens the chat in the timeline, moves the read marker and clears the unread count, and leaves the caret at the end of that chat's own draft.
- **CV-2 View rail tab** switches the sidebar between the combined inbox and each provider or account.
- **CV-3 `Ctrl+K` palette** searches chats, messages and commands from one input, and `Esc` closes it without clearing a marked message behind it.
- **CV-4 `Ctrl+1..9` slots** open the nth visible chat; holding `Ctrl` shows the slot badge on each row.
- **CV-5 Composer auto-focus and draft caret (PORU-45)** puts focus in the composer with the caret at the end of the restored draft after every way of opening a chat, and keeps each chat's draft separate.
- **CV-6 Drag and drop** stages each dropped file as a removable pill, attaches once no matter where it lands, and refuses an invalid file with a dismissible error.
- **CV-7 Plus menu** offers `Add GIF`, `Add Attachment`, `Add Emoji` and a view toggle labelled `Switch to WhatsApp view` or `Switch to Slack view` for the chat's current rendering.
- **CV-8 Emoji and GIF pickers** open from the plus menu; the emoji picker filters as the user types, the GIF picker searches on `Enter` or the search button, and both close on `Esc`.
- **CV-9 `@mention` and `:shortcode:` popups** open in the main composer and in the Slack thread composer (PORU-55), with arrow keys and `Tab` moving inside the popup and `Esc` closing only the popup.
- **CV-10 Archive-advance and undo (PORU-47)** moves to the next chat down after an archive, and `Ctrl+Z` brings the archived chat back until the user types again.
- **CV-11 Header workspace pill** names the provider and workspace, and appends ` · Group` for WhatsApp, Telegram and Signal group chats (PORU-54).
- **CV-12 Maximized launch (PORU-53)** opens a fresh window maximized from `1240x820` restore bounds, and a remembered window reopens maximized on its own monitor.

## How to get to it (user POV)

- Click any row in the sidebar.
- Click a tab on the left view rail, or press `Alt+I`, `Alt+1..9`, or `G` then `I`.
- Press `Ctrl+K` anywhere and type.
- Press `Ctrl+1` through `Ctrl+9`, holding `Ctrl` to see the badges first.
- Click the composer, or press `c` from the chat list, or press `Enter` on a focused chat row.
- Press `Esc` from the composer to move focus to the chat list.
- Drag a file from Explorer onto the composer, the sidebar, or the timeline.
- Click the plus button in the composer, then an entry in its menu.
- Type `@` for mentions or `:name:` for shortcodes in either composer.
- Press `Ctrl+E` in the composer to archive the open chat and open the next one down, then `Ctrl+Z` to undo.
- Launch `postbox.exe` with no `--window-state` to get the maximized default.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: app launched from a disposable data directory as in [README.md](./README.md), seeded with at least nine chats so `Ctrl+9` has a target, and `postboxctl.exe status` answering. Keep the window maximized as launched.

- **Click a sidebar row.** Visual check: the timeline header names the chat provider and workspace, and the caret is blinking at the end of that chat's draft. Then `target\release\postboxctl.exe status` reports the view and a `selected <provider>/<account>/<id>` line. Covered by `cargo test -p postbox-ui --features desktop-test chat_rows_render_previews_and_provider_badges`, `cargo test -p postbox-ui --features desktop-test main_header_shows_the_active_chat_workspace_and_actions` and `cargo test -p postbox-ui --features desktop-test clicking_chat_rows_leaves_the_caret_at_the_end_of_each_draft`.
- **Switch the view rail.** `target\release\postboxctl.exe view all` then `target\release\postboxctl.exe chats` returns every row; `target\release\postboxctl.exe view slack:T01` narrows to that account. Covered by `cargo test -p postbox-ui --features desktop-test sort_views_palette_syncs_selection_and_reorders_views` and `cargo test -p postbox-ui --features desktop-test clicking_a_view_tab_leaves_the_caret_in_the_composer`.
- **Open `Ctrl+K`.** Window shows the palette with a single input and grouped results; picking a chat leaves the caret in the composer. Covered by `cargo test -p postbox-ui --features desktop-test sidebar_search_header_opens_the_command_palette`, `cargo test -p postbox-ui --features desktop-test ctrl_k_opens_palette_and_switches_theme` and `cargo test -p postbox-ui --features desktop-test ctrl_k_chat_pick_leaves_the_caret_in_the_composer`.
- **Mark a message, then close the palette.** Press `Esc` and the marked message behind the palette is still marked. Covered by `cargo test -p postbox-ui --features desktop-test esc_closing_palette_does_not_clear_underlying_marked_message`.
- **Use `Ctrl+1..9`.** Hold `Ctrl` and the badges appear on the first nine rows; release to clear. Covered by `cargo test -p postbox-ui --features desktop-test hold_ctrl_shows_and_clears_slot_badges` and `cargo test -p postbox-ui --features desktop-test chat_list_shortcuts_fire_in_desktop_mode`.
- **Reopen a chat with a draft.** Type into the composer, switch away, switch back. The draft is restored and the caret sits at its end. Covered by `cargo test -p postbox-ui --features desktop-test composer_empty_ctrl_a_up_down_override_textarea_and_nonempty_restores_input`.
- **Jump from the voice bar.** Play a voice note in another chat, then click the bar's jump control: the chat opens and the caret lands in the composer. Covered by `cargo test -p postbox-ui --features desktop-test voice_bar_jump_leaves_the_caret_in_the_composer`.
- **Drop a file.** One pill appears per file, with the file name readable, a remove control, and a send action. Covered by `cargo test -p postbox-ui --features desktop-test drag_and_drop_external_paths_stages_file_in_composer` and `cargo test -p postbox-ui --features desktop-test composer_file_drops_render_readable_pills_remove_and_send`.
- **Drop onto another surface.** The sidebar and timeline forward the drop to the composer exactly once. Covered by `cargo test -p postbox-ui --features desktop-test file_drops_on_sidebar_timeline_and_open_plus_menu_attach_once`.
- **Drop garbage.** A dismissible error card appears and nothing is attached. Covered by `cargo test -p postbox-ui --features desktop-test invalid_composer_drop_shows_dismissible_error`.
- **Open the emoji picker.** Categories are listed, typing narrows the list on every keystroke, selection inserts into the draft, `Esc` closes. Covered by `cargo test -p postbox-ui --features desktop-test composer_emoji_button_categories_selection_and_close_work`.
- **Open the GIF picker.** It opens with or without a stored GIPHY key. Typing does not search; pressing `Enter` or clicking `giphy-search-btn` runs the search and the grid narrows, and `Esc` closes. Covered by `cargo test -p postbox-ui --features desktop-test composer_gif_button_opens_with_or_without_key_and_search_and_close_work`.
- **Open a mention popup in the main composer.** Type `@` or `:smile`, then move with the arrow keys and `Tab`; the popup owns those keys until `Esc` closes it. Covered by `cargo test -p postbox-ui --features desktop-test composer_mention_and_shortcode_popup_arrow_tab_escape_override_input`.
- **Open a mention popup in a Slack thread.** `Tab`, `Enter` and a click accept, `Esc` closes the popup without closing the thread panel. Covered by `cargo test -p postbox-ui --features desktop-test slack_thread_composer_mention_popup_tab_enter_click_and_escape`.
- **Archive from the composer, then undo.** `Ctrl+E` archives the open chat and opens the next one down; `Ctrl+Z` brings the archived chat back. Covered by `cargo test -p postbox-ui --features desktop-test ctrl_e_in_the_composer_opens_the_next_chat_down_and_ctrl_z_brings_the_chat_back` and `cargo test -p postbox-ui --features desktop-test ctrl_z_in_the_composer_undoes_the_archive_only_until_the_user_types`.
- **Read the group tag.** In a WhatsApp, Telegram or Signal group, the header pill reads `WhatsApp · Work · Group`. Covered by `cargo test -p postbox-ui --features desktop-test main_header_shows_the_active_chat_workspace_and_actions`.
- **Check the maximized default.** Launch with no `--window-state` on a clean profile: the window covers the monitor, and closing and reopening keeps it maximized on the same monitor. Covered by `cargo test -p postbox-ui --features desktop-test a_remembered_window_opens_maximized_on_the_same_monitor`.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- `postboxctl view` accepts `"all"` or `<provider>:<account_id>` only, for example `all`, `whatsapp:personal`, `slack:T01`. A bare provider name fails against a live app with `no such view: whatsapp` and exit 1, even though the CLI usage text still lists providers. Use `postboxctl select <id>` to open a specific chat.
- `Esc` moves focus one way only: from the composer to the chat list. It never moves focus from the timeline into the composer, and a run that expects the reverse is expecting a shortcut that does not exist.
- The emoji and GIF pickers do not need the composer focused, and `Ctrl+K` while a picker is open dismisses the picker **and** opens the palette in one keypress. A run that treats the palette as "picker still open" is misreading the screen.
- The emoji picker filters on every keystroke. The GIF picker does not: it waits for `Enter` or `giphy-search-btn`, so a screenshot taken mid-typing shows the unfiltered grid.
- The composer keeps a per-chat draft keyed by provider, account and chat id. A run that reuses the same chat id across accounts will look like the draft jumped.
- `Ctrl+Z` undoes the last archive only until the user types in the composer. Once the draft changes, `Ctrl+Z` is text undo again, so undo the archive before touching the draft.
- A launch with `--no-os-integration` has no control server, so `postboxctl.exe status` fails with `named pipes are Windows-only` on a non-Windows host, or a connect error on Windows. That is the flag working, not a bug.
- `Ctrl+1..9` targets the first nine rows of the current view. Switching views changes which chats those slots hold.
- A real Postbox running on the same Windows user owns the single-instance mutex and both pipes. A second launch prints `Postbox is already running; handed the request over.` and exits without a window.
