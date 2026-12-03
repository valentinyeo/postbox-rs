# Postbox verification map

This directory is the maintained source for verifying the user-facing behavior of Postbox. Read the index before driving the app, then use the matching feature page as the recipe.

Postbox is one window: a sidebar of chats on the left, a view rail down the left edge, a message timeline in the middle, and a composer at the bottom. There is no toolbar.

## Baseline preconditions

- A Windows host or a GitHub-hosted `windows-latest` runner. The GPUI window does not open on a headless Linux host.
- `postbox.exe` and `postboxctl.exe` built from the head under test: `cargo build --release -p postbox-app --features desktop` and `cargo build --release -p postbox-ctl`. Never on the VPS.
- A disposable data directory, `$Temp = Join-Path $env:TEMP "postbox-verify-$PID"`, and every path rooted inside it.
- Point the per-user data directory at `$Temp` before launching: `$env:LOCALAPPDATA = $Temp` on Windows, `XDG_DATA_HOME=$Temp` on Unix. Postbox has **no `--data-dir` flag**. `--db` moves only `postbox.db` with its `-wal` and `-shm` siblings, and `--keymap` moves only `keymap.json`. The environment variable is what keeps the `hub-media` cache, `updater.log`, `exit-records.jsonl`, pending crash uploads and the Unix control socket out of the real profile.
- Launch with `--db $Temp\postbox.db --keymap $Temp\keymap.json`, plus `--hub-url http://127.0.0.1:<port> --allow-loopback` when a Hub stub is running, or with no Hub at all. Both produce a usable window. Without a Hub the empty state shows the `#hub-status-card` setup card.
- A fresh launch with no remembered geometry opens **maximized by default**, from `1240x820` restore bounds. `--window-state` is how the updater relaunch carries geometry forward; do not pass it on a first launch you want maximized.
- `--no-os-integration` when a real Postbox may be running on the machine. It also removes `postboxctl`, so drive from the window or from the GPUI tests.
- Run `postboxctl.exe --dry-run status` and `postboxctl.exe status` before the first drive. Require a matching version, the expected view, a rising frame count, bounded RAM and a drained outbox. See the Doctor section of [SKILL.md](../SKILL.md).
- Never drive an instance this verification run did not start.
- Staged update files (`postbox.exe.staged`, `postbox.exe.staged.exe`, `postbox.exe.old`) always land beside `postbox.exe` in `install_dir`. No flag or environment variable moves them, so a run that exercised the updater leaves them in the directory you launched from.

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
- Release proof is the CI check-run JSON for the pushed `headSha`, the release asset listing with size and digest, and either the manifest cross-check or `sha256sum -c SHA256SUMS.txt` with the payload downloaded.
- Live latency proof is `$PROOF_DIR/arrival-latency.json` from [../scripts/measure-arrival-latency.py](../scripts/measure-arrival-latency.py), run from the VPS with `--channels whatsapp,slack`. It measures the Hub end of arrival only; the local SQLite commit and the GPUI paint still need Windows.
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

- [Chat switching and composer](./chat-switching-and-composer.md) covers sidebar rows, the view rail, `Ctrl+K`, `Ctrl+1..9`, composer focus and caret, the `+` menu, `@mention` and `:shortcode:` popups, drag-and-drop attachments, the emoji and GIF pickers, and `Ctrl+E` archive-advance with `Ctrl+Z` undo.
- [Messages, replies and media](./messages-replies-and-media.md) covers bubbles and long URL wrapping, the hover Reply and Delete controls, the reply preview, Slack threads, reactions, Hub send error text, the photo lightbox and inline video.
- [Voice notes and playback](./voice-notes-and-playback.md) covers the in-chat voice pill, the top playback bar, the recording strip, inline raw transcripts, the speed cycler and `Ctrl+D` dictation.
- [Sync, search and archive](./sync-search-and-archive.md) covers the Hub `/v1/wazig/*` REST and SSE sync, non-blocking live arrival, FTS5 search, WhatsApp and local archive with advance and undo, outbox retries, and the live arrival latency harness.
- [Updater and control pipe](./updater-and-control-pipe.md) covers the release check on focus and every 2 minutes, SHA-256 verification, the restart card and the persistent `Update v0.1.xxx` pill, the maximized atomic relaunch and the `postboxctl` channel.
