# Chat switching and composer

The sidebar lists every chat across WhatsApp, Slack, Telegram and Signal, grouped by the view rail on the left edge. Clicking a row, pressing a slot number, or searching in `Ctrl+K` opens that chat, and the composer at the bottom takes focus with the caret where the user left the draft. Files dropped on the window stage as attachment pills, and the plus menu opens the emoji and GIF pickers.

## Sub-features

- **CV-1 Sidebar row click** opens the chat in the timeline, moves the read marker and clears the unread count.
- **CV-2 View rail tab** switches the sidebar between the combined inbox and each provider or account.
- **CV-3 `Ctrl+K` palette** searches chats, messages and commands from one input, and `Esc` closes it without clearing a marked message behind it.
- **CV-4 `Ctrl+1..9` slots** open the nth visible chat; holding `Ctrl` shows the slot badge on each row.
- **CV-5 Composer focus and caret** returns to the composer with the caret at the end of the saved draft when the chat is reopened.
- **CV-6 Drag and drop** stages each dropped file as a removable pill, attaches once no matter where it lands, and refuses an invalid file with a dismissible error.
- **CV-7 Emoji and GIF pickers** open from the composer plus menu, filter as the user types, and close on `Esc`.

## How to get to it (user POV)

- Click any row in the sidebar.
- Click a tab on the left view rail, or press `Alt+I`, `Alt+1..9`, or `G` then `I`.
- Press `Ctrl+K` anywhere and type.
- Press `Ctrl+1` through `Ctrl+9`, holding `Ctrl` to see the badges first.
- Click the composer, or press `Esc` from the timeline to return focus to it.
- Drag a file from Explorer onto the composer, the sidebar, or the timeline.
- Click the plus button in the composer, then the emoji or GIF entry.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: app launched from a disposable data directory as in [README.md](./README.md), seeded with at least nine chats so `Ctrl+9` has a target, and `postboxctl.exe status` answering.

- **Click a sidebar row.** Visual check: the timeline header names the chat provider and workspace. Then `target\release\postboxctl.exe status` reports `view` for the current view and a `selected <provider>/<account>/<id>` line. Covered by `cargo test -p postbox-ui --features desktop-test chat_rows_render_previews_and_provider_badges`.
- **Switch the view rail.** `target\release\postboxctl.exe view whatsapp` then `target\release\postboxctl.exe chats --provider whatsapp` returns only WhatsApp rows. Covered by `cargo test -p postbox-ui --features desktop-test sort_views_palette_syncs_selection_and_reorders_views`.
- **Open `Ctrl+K`.** Window shows the palette with a single input and grouped results. Covered by `cargo test -p postbox-ui --features desktop-test sidebar_search_header_opens_the_command_palette` and `cargo test -p postbox-ui --features desktop-test ctrl_k_opens_palette_and_switches_theme`.
- **Use `Ctrl+1..9`.** Hold `Ctrl` and the badges appear on the first nine rows; release to clear. Covered by `cargo test -p postbox-ui --features desktop-test hold_ctrl_shows_and_clears_slot_badges` and `cargo test -p postbox-ui --features desktop-test chat_list_shortcuts_fire_in_desktop_mode`.
- **Reopen a chat with a draft.** Type into the composer, switch away, switch back. The draft is restored and the caret sits at its end. Covered by `cargo test -p postbox-ui --features desktop-test composer_empty_ctrl_a_up_down_override_textarea_and_nonempty_restores_input`.
- **Drop a file.** One pill appears per file, with the file name readable, a remove control, and a send action. Covered by `cargo test -p postbox-ui --features desktop-test drag_and_drop_external_paths_stages_file_in_composer` and `cargo test -p postbox-ui --features desktop-test composer_file_drops_render_readable_pills_remove_and_send`.
- **Drop onto another surface.** The sidebar and timeline forward the drop to the composer exactly once. Covered by `cargo test -p postbox-ui --features desktop-test file_drops_on_sidebar_timeline_and_open_plus_menu_attach_once`.
- **Drop garbage.** A dismissible error card appears and nothing is attached. Covered by `cargo test -p postbox-ui --features desktop-test invalid_composer_drop_shows_dismissible_error`.
- **Open the emoji picker.** Categories are listed, selection inserts into the draft, `Esc` closes. Covered by `cargo test -p postbox-ui --features desktop-test composer_emoji_button_categories_selection_and_close_work`.
- **Open the GIF picker.** It opens with or without a stored GIPHY key, search narrows the grid, `Esc` closes. Covered by `cargo test -p postbox-ui --features desktop-test composer_gif_button_opens_with_or_without_key_and_search_and_close_work`.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- A launch with `--no-os-integration` has no control server, so `postboxctl.exe status` fails with `named pipes are Windows-only` on a non-Windows host, or a connect error on Windows. That is the flag working, not a bug.
- `postboxctl view` accepts a view id or a provider name, not a chat id. Use `postboxctl select <id>` to open a specific chat.
- `Ctrl+1..9` targets the first nine rows of the current view. Switching views changes which chats those slots hold.
- The composer keeps a per-chat draft keyed by provider, account and chat id. A run that reuses the same chat id across accounts will look like the draft jumped.
- The emoji and GIF pickers need the composer focused. Pressing `Ctrl+K` while a picker is open closes the picker first.
- A real Postbox running on the same Windows user owns the single-instance mutex and both pipes. A second launch prints `Postbox is already running; handed the request over.` and exits without a window.
