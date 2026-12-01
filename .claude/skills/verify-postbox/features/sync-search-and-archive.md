# Sync, search and archive

Postbox keeps a local SQLite mirror of the Hub. On launch it fetches the chat list and message pages over `/v1/wazig/*` REST, then follows the SSE event stream at `/v1/wazig/events` and streams new messages into the timeline with zero polling. Search runs against a local FTS5 index, so results appear on the first keystroke. Archiving a WhatsApp chat tells the Hub through `/v1/wazig/archive`, archiving a Slack, Telegram or Signal chat stays local, and `archive forever` keeps a chat archived through new messages. Sends go through an outbox that retries on a backoff schedule and drains when the Hub comes back.

## Sub-features

- **SA-1 Hub REST sync** fetches `/v1/wazig/chats`, `/v1/wazig/messages?chat=&limit=&before=` and the media and avatar endpoints and stores them locally.
- **SA-2 SSE sync** follows `/v1/wazig/events`, resumes from the last event id, and updates the sidebar and timeline without polling.
- **SA-3 FTS5 search** matches on the first keystroke with prefix and diacritic tolerance and excludes deleted and empty messages.
- **SA-4 Archive** routes `/v1/wazig/archive` for WhatsApp and keeps Slack, Telegram and Signal archives local, with `archive forever` surviving new messages and `unarchive` restoring.
- **SA-5 Bulk archive** uses `/v1/wazig/archive-batch` for selecting many chats at once and falls back locally on a Hub failure.
- **SA-6 Outbox** queues sends with FIFO order, honours `not_before`, mints a fresh client id for an explicit retry, and never auto-resends an uncertain pre-dispatch send after a crash.
- **SA-7 Offline queue** keeps accepting sends while the Hub is down and drains on reconnect.

## How to get to it (user POV)

- Launch the app with a Hub reachable. The header moves from `Connecting` to the active chat's workspace.
- Type in `Ctrl+K` to search, or use the search entry in the palette.
- Right-click a chat row for Pin, Archive and Archive forever, or press `E` on the selected chat.
- Switch to the archived view with the rail or `Ctrl+K` to see archived chats and unarchive from there.
- Select all chats with `Ctrl+A` in an empty composer, then `Ctrl+E` to archive the batch.
- Send a message with the Hub offline, restart the app, then bring the Hub back and watch the outbox drain.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: app launched from a disposable data directory as in [README.md](./README.md), either against a Hub stub or with no Hub at all, seeded with both archived and unarchived chats, and `postboxctl.exe status` answering.

- **Read the local mirror.** `target\release\postboxctl.exe chats` lists provider, account, chat id and title from the store, and `target\release\postboxctl.exe chats --archived` lists only the archived rows. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage`.
- **Search.** `target\release\postboxctl.exe search "two words"` returns matching messages from the local FTS5 index with no Hub call. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (FTS5 prefix and diacritics) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (empty query, no hits, snippet bounds).
- **Archive one chat.** `target\release\postboxctl.exe archive C02`, then `target\release\postboxctl.exe chats --archived` shows it and `target\release\postboxctl.exe chats` no longer does. Covered by `cargo test -p postbox-ui --features desktop-test chat_menu_archive_archives_normally_and_offers_unarchive_in_the_archived_view`.
- **Unarchive.** `target\release\postboxctl.exe unarchive C02` puts it back in the inbox. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (WhatsApp archive roundtrip).
- **Archive forever.** Right-click, choose Archive forever, then let a new message arrive. The chat stays archived. `target\release\postboxctl.exe chats --archived --all` still lists it. Covered by `cargo test -p postbox-ui --features desktop-test chat_menu_archive_forever_keeps_the_chat_archived_through_new_messages`.
- **Bulk archive.** `target\release\postboxctl.exe archive-many a b` archives both, and `target\release\postboxctl.exe archive-many a --unarchive` restores one. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (bulk archive batch endpoint) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (partial failure and local fallback).
- **Sync without polling.** A Hub event changes the sidebar and the timeline. Covered by `cargo test -p postbox-ui --features desktop-test sync_bridge_event_updates_sidebar_and_timeline_with_zero_polling`.
- **SSE resume.** A reconnect resumes from the last event id and a gap raises the toast. Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (SSE receives and resumes) and `cargo test -p postbox-e2e --test tier3_pairwise_combos` (reconnect gap toast).
- **Outbox ordering and retries.** Covered by `cargo test -p postbox-e2e --test tier1_feature_coverage` (FIFO, `not_before`, idempotent retry, fresh id on user retry) and `cargo test -p postbox-e2e --test tier2_boundary_corner` (409 ambiguity, crash recovery, millisecond boundary, attachment tamper).
- **Offline drain.** Covered by `cargo test -p postbox-e2e --test tier4_real_world_workloads` (offline outage, crash recovery, reconnect drain) and `cargo test -p postbox-e2e --test tier3_pairwise_combos` (cross-chat non-blocking).
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- Search is local FTS5, not a Hub endpoint. A missing result means the mirror lacks the message, not that the Hub query failed.
- The Hub paths are `/v1/wazig/chats`, `/v1/wazig/messages`, `/v1/wazig/events`, `/v1/wazig/send`, `/v1/wazig/mark-read`, `/v1/wazig/archive`, `/v1/wazig/archive-batch`, `/v1/wazig/react`, `/v1/wazig/delete` and the media, avatar and workspace-icon routes. There is no `/v1/wazig/search`.
- Archive semantics differ by provider. WhatsApp archives on the Hub; Slack, Telegram and Signal archive locally. A run that expects a Hub call for a Slack archive is testing the wrong surface.
- A launch without `--hub-url` and without stored credentials shows the `hub_not_configured` setup card. Every offline feature still works there, but nothing syncs.
- `--allow-loopback` or an explicit `--hub-url` is required for a local Hub. A loopback URL without it is rejected as an invalid Hub URL.
- An outbox entry that survived a crash in the uncertain pre-dispatch state is held, not sent. A held entry is correct behavior; clearing it by hand hides the bug you were proving.
- `postboxctl status` reports `pending_outbox`. A healthy drained state is `0`, and a non-zero value that never moves means the Hub is unreachable, not that the outbox is broken.
