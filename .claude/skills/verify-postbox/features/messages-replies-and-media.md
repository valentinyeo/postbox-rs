# Messages, replies and media

The timeline renders WhatsApp-style bubbles or a flat Slack column depending on the chat. Long text and long URLs wrap inside the bubble instead of overflowing, a hover bar offers Reply on the pointed message, and the composer shows a reply preview that clears with `Esc`. Slack threads open in a right-hand panel aligned on one gutter, reactions land on the message they were clicked from, and video attachments show an inline thumbnail that opens a full player.

## Sub-features

- **MM-1 Bubbles and wrapping** keep received and sent bubbles at a readable width, with links breaking inside the bubble instead of widening it.
- **MM-2 Hover Reply** puts a Reply button on the pointed message and targets that exact message.
- **MM-3 Reply preview** shows the quoted message above the composer and cancels on `Esc` without touching the draft.
- **MM-4 Slack threads** open in a panel on one gutter, always flat, with the broadcast row above the dock seam.
- **MM-5 Reactions** apply to the clicked message, with retries at 3s, 10s and 30s and a double-click thumbs-up on a received WhatsApp bubble.
- **MM-6 Inline video** shows a thumbnail with a badge, opens a player on double click, and supports `F11`, `Esc`, space, mute and scrub.
- **MM-7 Link opening** renders links as blue spans and opens them from the composer with `Ctrl+O`.

## How to get to it (user POV)

- Open any chat with messages and point at a message.
- Hover a message to reveal its hover bar, then click Reply.
- Press `Esc` to cancel a reply, or click the preview's close control.
- In a Slack channel, click a message's thread affordance to open the thread panel.
- Click a reaction chip, or double-click a received WhatsApp bubble.
- Double-click a video thumbnail, or press `F11` inside the open player.
- Press `Ctrl+O` from the composer to open the link palette.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: app launched from a disposable data directory as in [README.md](./README.md), a chat open with at least one long-URL message, one video attachment and one Slack channel with a thread. `postboxctl.exe status` answering.

- **Read the timeline.** `target\release\postboxctl.exe messages --limit 20` prints `chat_id<TAB>id<TAB>sender<TAB>body` for the active chat and the same bodies appear in the window. Covered by `cargo test -p postbox-ui --features desktop-test renders_shell_with_zero_toolbar_and_window_title`.
- **Long URL wrapping.** The message keeps its bubble width and the link wraps inside it. Covered by `cargo test -p postbox-ui --features desktop-test long_whatsapp_text_with_links_wraps_inside_the_bubble` and `cargo test -p postbox-ui --features desktop-test a_long_link_label_gains_break_opportunities_without_changing_its_text`.
- **Links are clickable.** Links render as distinct blue spans and open from the palette. Covered by `cargo test -p postbox-ui --features desktop-test message_links_render_as_blue_clickable_spans` and `cargo test -p postbox-ui --features desktop-test ctrl_o_from_the_composer_opens_the_open_palette_and_enter_opens_the_link`.
- **Hover Reply.** The button targets the pointed message, and the preview cancels without clearing the draft. Covered by `cargo test -p postbox-ui --features desktop-test hover_reply_button_targets_the_message_and_the_preview_cancels_it`.
- **Slack thread from a reply.** In a folded Slack channel the reply button opens the thread panel instead. Covered by `cargo test -p postbox-ui --features desktop-test hover_reply_button_opens_the_thread_in_a_folded_slack_channel`.
- **Slack thread layout.** Rows stay flat on one gutter, the broadcast row sits above the dock seam, and a wide reply plus a long URL stay inside the panel. Covered by `cargo test -p postbox-ui --features desktop-test slack_thread_rows_stay_flat_and_never_show_a_raw_epoch`, `cargo test -p postbox-ui --features desktop-test thread_broadcast_row_sits_above_the_dock_seam` and `cargo test -p postbox-ui --features desktop-test a_long_url_and_a_wide_reply_stay_inside_the_thread_panel`.
- **Reactions.** The chip lands on the clicked message, not the selected one. Covered by `cargo test -p postbox-ui --features desktop-test per_message_reaction_controls_use_the_clicked_message` and `cargo test -p postbox-ui --features desktop-test wa_received_bubble_double_click_toggles_thumbs_up_and_chip_click_stops_propagation`.
- **Reaction retries.** A failing send retries at 3s, 10s and 30s and then parks. Covered by `cargo test -p postbox-ui --features desktop-test reaction_retry_timer_fires_at_3s_10s_30s_and_parks_at_zero_when_idle`.
- **Video thumbnail and player.** The thumbnail is decoded once, cached and badged; double click opens the player and the keys work. Covered by `cargo test -p postbox-ui --features desktop-test video_thumbnail_is_extracted_once_cached_and_painted_with_badge` and `cargo test -p postbox-ui --features desktop-test double_click_opens_player_and_f11_escape_space_mute_scrub_all_work`.
- **Leaving a chat stops playback.** Switching chats closes the player and releases its frame. Covered by `cargo test -p postbox-ui --features desktop-test switching_chats_stops_the_player_and_releases_its_frame`.
- **Slack wire behavior.** Thread broadcast send, thread-root depth cap and cycle guard live in the integration ladder: `cargo test -p postbox-e2e --test tier1_feature_coverage` and `cargo test -p postbox-e2e --test tier2_boundary_corner`.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- Video thumbnail decode is native Windows Media Foundation. The bounded GPUI test proves the state machine and the paint path with a mock backend, not DXVA decode. Claiming hardware decode needs a native Windows run with a real file.
- A reply targets a message id inside one chat. Switching chats mid-reply keeps the preview scoped to the chat it started in; a preview that survives a chat switch is a bug, not a saved draft.
- Slack threads are always flat regardless of the fold toggle on the main timeline. A verification run that expects bubbles in a thread is testing the wrong surface.
- The reaction retry timers only fire while the window is active. A run with the window backgrounded parks the retry and looks stuck.
- `postboxctl messages` prints the stored body, so a rendered-only style (mrkdwn, mentions) will look plain there. Compare the window, not the CLI, for rendering claims.
- The link palette is `Ctrl+O`, not the browser `Ctrl+L`. `Ctrl+O` on a link-free message shows an empty palette, and `Esc` closes it without opening anything.
