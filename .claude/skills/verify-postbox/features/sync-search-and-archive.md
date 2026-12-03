# Sync, search and archive

Postbox keeps a local SQLite mirror of the Hub. On launch it fetches the chat list and message pages over `/v1/wazig/*` REST, then follows the SSE event stream at `/v1/wazig/events` and streams new messages into the timeline without the UI polling anything. Search runs against a local FTS5 index, so results appear on the first keystroke. Archiving a WhatsApp chat tells the Hub through `/v1/wazig/archive`, archiving a Slack, Telegram or Signal chat stays local, `archive forever` keeps a chat archived through new messages, and an archive moves to the next chat down with a 20-step undo. Sends go through an outbox that retries on a backoff schedule and drains when the Hub comes back.

## Sub-features

- **SA-1 Hub REST sync** fetches `/v1/wazig/chats`, `/v1/wazig/messages?chat=&limit=&before=`, the Slack emoji index and media routes, and the media, avatar and workspace-icon endpoints, and stores them locally.
- **SA-2 SSE sync** follows `/v1/wazig/events`, resumes from the last event id, and updates the sidebar and timeline without the UI polling.
- **SA-3 FTS5 search** matches on the first keystroke with prefix and diacritic tolerance and excludes deleted and empty messages.
- **SA-4 Archive** routes `/v1/wazig/archive` for WhatsApp and keeps Slack, Telegram and Signal archives local, with `archive forever` surviving new messages and `unarchive` restoring.
- **SA-5 Bulk archive** uses `/v1/wazig/archive-batch` for selecting many chats at once and falls back locally on a Hub failure.
- **SA-6 Outbox** queues sends with FIFO order, honours `not_before`, mints a fresh client id for an explicit retry, and never auto-resends an uncertain pre-dispatch send after a crash.
- **SA-7 Offline queue** keeps accepting sends while the Hub is down and drains on reconnect.
- **SA-8 Live message arrival latency** measures real end-to-end arrival over HTTPS against the live Hub for WhatsApp and Slack, including `/v1/wazig/chats` health and automatic probe cleanup.
- **SA-9 Non-blocking live sync (PORU-46/56)** prefetches the open chat and up to four non-open chats on an SSE event, scopes single-provider batches with `provider=<p>`, and keeps slow sends, deletes, reactions, mark-reads, archives, icon fetches and emoji fetches off the SSE loop.
- **SA-10 Archive advance and undo (PORU-47)** moves to the next chat down on archive, and `Ctrl+Z` restores the last archive until the user types.
- **SA-11 Hub send error surfacing (PORU-54)** shows the Hub's own `error` or `message` text on a failed or ambiguous send instead of a generic label.

## How to get to it (user POV)

- Launch the app with a Hub reachable. The empty state's `#hub-status-card` moves from `Connecting to Hub...` to connected, and the header names the active chat's workspace.
- Type in `Ctrl+K` to search, or use the search entry in the palette.
- Right-click a chat row for Pin, Archive and Archive forever, or press `E` on the selected chat.
- Press `E` in the chat list, or `Ctrl+E` in the composer, to archive the open chat and open the next one down; press `Ctrl+Z`, or `Z` in the chat list, to bring it back.
- Press `Ctrl+Shift+E` to archive the selected chat forever.
- Switch to the archived view with the rail or `Ctrl+K` to see archived chats and unarchive from there.
- Select all chats with `Ctrl+A` in an empty composer, then `Ctrl+E` to archive the batch.
- Send a message with the Hub offline, restart the app, then bring the Hub back and watch the outbox drain.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: app launched from a disposable data directory as in [README.md](./README.md), either against a Hub stub or with no Hub at all, seeded with both archived and unarchived chats, and `postboxctl.exe status` answering. For the latency checks, a Hub token reachable from the VPS.

- **Read the local mirror.** `target\release\postboxctl.exe chats` lists provider, account, chat id and title from the store, and `target\release\postboxctl.exe chats --archived` lists only archived rows. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage`.
- **Search.** `target\release\postboxctl.exe search "two words"` returns matching messages from the local FTS5 index with no Hub call. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (FTS5 prefix and diacritics) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (empty query, no hits, snippet bounds).
- **Archive one chat.** `target\release\postboxctl.exe archive C02`, then `target\release\postboxctl.exe chats --archived` shows it and `target\release\postboxctl.exe chats` no longer does. Covered by `cargo test -p postbox-ui --features desktop-test chat_menu_archive_archives_normally_and_offers_unarchive_in_the_archived_view`.
- **Unarchive.** `target\release\postboxctl.exe unarchive C02` puts it back in the inbox. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (WhatsApp archive roundtrip).
- **Archive forever.** Right-click, choose Archive forever, then let a new message arrive. The chat stays archived. `target\release\postboxctl.exe chats --archived` still lists it. `Ctrl+Shift+E` does the same for the selected chat. Covered by `cargo test -p postbox-ui --features desktop-test chat_menu_archive_forever_keeps_the_chat_archived_through_new_messages` and `cargo test -p postbox-ui --features desktop-test ctrl_shift_e_archives_the_selected_chat_forever`.
- **Bulk archive.** `target\release\postboxctl.exe archive-many a b` archives both, and `target\release\postboxctl.exe archive-many a --unarchive` restores one. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (bulk archive batch endpoint) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (partial failure and local fallback).
- **Archive advance and undo.** `Ctrl+E` in the composer archives the open chat and opens the next one down; `Ctrl+Z` brings the archived chat back. The same works with `E` and `Z` in the chat list, and `Ctrl+K` offers `Undo last archive`. Covered by `cargo test -p postbox-ui --features desktop-test ctrl_e_in_the_composer_opens_the_next_chat_down_and_ctrl_z_brings_the_chat_back`, `cargo test -p postbox-ui --features desktop-test e_in_the_chat_list_opens_the_next_chat_down_and_z_restores_the_chat` and `cargo test -p postbox-ui --features desktop-test ctrl_z_in_the_composer_undoes_the_archive_only_until_the_user_types`.
- **Sync without polling.** A Hub event changes the sidebar row, and a live append follows the timeline tail. Covered by `cargo test -p postbox-ui --features desktop-test sync_bridge_event_updates_sidebar_and_timeline_with_zero_polling` and `cargo test -p postbox-ui --features desktop-test live_appends_follow_the_tail_without_moving_a_history_reader`.
- **Slow work never blocks live messages.** With a delete and an outbox send stalled, a live business message still arrives. Covered by `cargo test -p postbox-app stalled_delete_and_outbox_send_do_not_block_live_business_messages` and `cargo test -p postbox-app sse_prefetches_non_open_messages_while_chat_list_is_blocked`.
- **WhatsApp alias matching.** A same-account `@lid` event matches its `@s.whatsapp.net` chat in both directions, and never across accounts. Covered by `cargo test -p postbox-app sse_open_chat_matches_only_same_account_whatsapp_lid_aliases` and `cargo test -p postbox-hub whatsapp_lid_aliases_normalize_both_directions_only_within_the_same_account`.
- **Lagging rows catch up.** A cached row with a lagging preview catches up without a timestamp advance. Covered by `cargo test -p postbox-app chat_rows_catch_up_lagging_cached_messages_without_a_timestamp_advance`.
- **SSE resume.** A reconnect resumes from `Last-Event-ID`, replays the missed messages, raises an OS notification for each replayed incoming message, resurfaces an archived chat and honours a deep link. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (SSE receives and resumes) and `cargo test -p postbox-e2e --test tier3_pairwise_combos t3_13_sse_reconnect_gap_toast_baseline_and_deep_link_click`.
- **Hub error text on a failed send.** A failed or ambiguous send shows the Hub's own reason on the bubble. Covered by `cargo test -p postbox-app failed_send_keeps_the_hub_error_text_for_the_bubble_poru_54` and `cargo test -p postbox-ui --features desktop-test ambiguous_failed_badge_names_the_server_reason`.
- **Outbox ordering and retries.** Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (FIFO, `not_before`, idempotent retry, fresh id on user retry) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (409 ambiguity, crash recovery, millisecond boundary, attachment tamper).
- **Offline drain.** Covered by `cargo test -p postbox-e2e --test tier4_real_world_workloads` (offline outage, crash recovery, reconnect drain) and `cargo test -p postbox-e2e --test tier3_pairwise_combos` (cross-chat non-blocking).
- **Live arrival latency (SA-8).** From the VPS:

  ```sh
  .claude/skills/verify-postbox/scripts/measure-arrival-latency.py \
    --channels whatsapp,slack > "$PROOF_DIR/arrival-latency.json"
  ```

  The report's `chats_checks` gives each provider's `/v1/wazig/chats` status and elapsed ms, and each probe gives `sse_arrival_ms`, `first_messages_fetch_ms`, `fetch_attempts`, `total_to_visible_ms`, `send_ack_ms` and `cleanup`. Add `--max-wa-ms` or `--max-slack-ms` to turn a budget into an exit code.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- Search is local FTS5, not a Hub endpoint. A missing result means the mirror lacks the message, not that the Hub query failed.
- The Hub paths are `/v1/wazig/chats`, `/v1/wazig/messages`, `/v1/wazig/events`, `/v1/wazig/send`, `/v1/wazig/mark-read`, `/v1/wazig/archive`, `/v1/wazig/archive-batch`, `/v1/wazig/react`, `/v1/wazig/delete`, `/v1/wazig/slack/emoji`, `/v1/wazig/slack/emoji/media` and the media, avatar and workspace-icon routes. There is no `/v1/wazig/search`.
- `"Connecting to Hub..."` is not in the chat header. It appears in the `#hub-status-card`, the empty sidebar, the `Ctrl+K` palette, and `postboxctl status` as `|connecting`. A run that screenshots the chat header looking for it is looking in the wrong place.
- `postboxctl chats --archived` lists only archived chats. `postboxctl chats --all` drops the archived filter and returns inbox and archived rows together, so `--archived --all` behaves like `--all`.
- Archive semantics differ by provider. WhatsApp archives on the Hub; Slack, Telegram and Signal archive locally. A run that expects a Hub call for a Slack archive is testing the wrong surface.
- Archive undo holds 20 steps. Older archives drop off the bottom, and `Ctrl+Z` in the composer stops undoing the archive as soon as the user types; a bare `Z` in the composer types a letter instead of undoing.
- A launch without `--hub-url` and without stored credentials shows the `#hub-status-card` setup card. Every offline feature still works there, but nothing syncs.
- `--allow-loopback` or an explicit `--hub-url` is required for a local Hub. A loopback URL without it is rejected as an invalid Hub URL.
- An outbox entry that survived a crash in the uncertain pre-dispatch state is held, not sent. A held entry is correct behavior; clearing it by hand hides the bug you were proving.
- `postboxctl status` reports the outbox count in the `outbox <n>` field. A healthy drained state is `0`, and a non-zero value that never moves means the Hub is unreachable, not that the outbox is broken.
- The UI never polls, but `SyncEngine` keeps a 60s safety and wake-gap REST fallback with a 10s check interval. A message that arrives with the SSE stream silently dropped can therefore take 60-70s to appear: `HubClient::sse` sets no read timeout, so a half-open connection is not noticed until the safety poll runs.
- A brand-new chat that is not in the local cache costs two round trips before anything renders, and Slack's own server-side polling adds variance the client cannot remove. Do not read either one as a Postbox regression.
