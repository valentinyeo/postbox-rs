# Postbox verification map

This directory is the maintained source for verifying the user-facing behavior of Postbox. Read the index before driving the app, then use the matching feature page as the recipe.

Postbox is one window: a sidebar of chats on the left, a view rail down the left edge, a message timeline in the middle, and a composer at the bottom. There is no toolbar.

## Baseline preconditions

- A Windows host or a GitHub-hosted `windows-latest` runner. The GPUI window does not open on a headless Linux host.
- `postbox.exe` and `postboxctl.exe` built from the head under test: `cargo build --release -p postbox-app --features desktop` and `cargo build --release -p postbox-ctl`. Never on the VPS.
- A disposable data directory, `$Temp = Join-Path $env:TEMP "postbox-verify-$PID"`, and every path rooted inside it.
- Launch with `--db $Temp\postbox.db --keymap $Temp\keymap.json`, plus `--hub-url http://127.0.0.1:<port> --allow-loopback` when a Hub stub is running, or with no Hub at all. Both produce a usable window; without a Hub the header shows the `hub_not_configured` setup card.
- `--no-os-integration` when a real Postbox may be running on the machine. It also removes `postboxctl`, so drive from the window or from the GPUI tests.
- Run `postboxctl.exe --dry-run status` and `postboxctl.exe status` before the first drive. Require a matching version, the expected view, a rising frame count, bounded RAM and a drained outbox. See the Doctor section of [SKILL.md](../SKILL.md).
- Never drive an instance this verification run did not start.

## Driving conventions

- Start every recipe from the baseline state unless its preconditions say otherwise.
- Treat every command as literal. Keep quoted names, flags and test names unchanged.
- Run window actions through the GPUI desktop tests listed on each page, or by hand on a Windows dev box.
- Run app-state actions through `postboxctl.exe <command>`, and record the request and the response line.
- Prefer a targeted test plus one `postboxctl` read over a full `cargo test --workspace`. The full gate is CI's job, not the loop's.
- Restore seeded data after a mutation. Do not remove proof artifacts during cleanup.
- A `postboxctl` command exits 0 on a successful answer, 1 when the response reports an error or the endpoint is unreachable, and 2 when the command line does not parse.

## Proof and skip reporting

- Capture the user action and the resulting state, not only the final screen.
- Window proof is a screenshot of the running window with the header and the affected region visible, plus the name of the desktop test that covers the same path.
- Control proof is the `postboxctl` command, its stdout, its stderr and its exit code.
- Mutation proof is a second read-only `postboxctl` call that observes the stored value after the change, for example `postboxctl.exe chats --archived` after an archive.
- Release proof is the CI run JSON for the pushed `headSha`, the release asset listing, and `sha256sum -c SHA256SUMS.txt`.
- Record the feature ID and entry point used with every artifact.
- Report an unreachable path with the attempted command and the unmet precondition. Name whether the proof was bounded headless or native Windows. They are not interchangeable.
- Do not report a skipped entry point as verified through a different path.

## Feature entry contract

Each feature page starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with postboxctl and GPUI desktop tests` starts with `Preconditions:` and uses labeled bullets that pair each user action with an exact command and observable result.
4. `Gotchas` lists traps that can waste or invalidate a verification run.

Keep implementation details out of the map. Name only user paths, stable handles, required state, commands and observable proof.

## Features

- [Chat switching and composer](./chat-switching-and-composer.md) covers sidebar rows, the view rail, `Ctrl+K`, `Ctrl+1..9`, composer focus and caret, drag-and-drop attachments and the emoji and GIF pickers.
- [Messages, replies and media](./messages-replies-and-media.md) covers bubbles and long URL wrapping, the hover Reply button and reply preview, Slack threads, reactions and inline video.
- [Voice notes and playback](./voice-notes-and-playback.md) covers the in-chat voice pill, the top playback bar, the recording strip, cached transcripts and `Ctrl+D` dictation.
- [Sync, search and archive](./sync-search-and-archive.md) covers the Hub `/v1/wazig/*` REST and SSE sync, FTS5 search, WhatsApp and local archive, and outbox retries.
- [Updater and control pipe](./updater-and-control-pipe.md) covers the release check on focus and every 2 minutes, SHA-256 verification, the `Update v0.1.xxx` pill, the atomic relaunch and the `postboxctl` channel.
