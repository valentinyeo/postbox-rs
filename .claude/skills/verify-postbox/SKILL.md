---
name: verify-postbox
description: Prove a Postbox change the way the user meets it. Postbox is a Windows GPUI desktop messaging client (postbox.exe) with a companion control CLI (postboxctl.exe) and GitHub-hosted CI that publishes the Windows x64 release. Use for /verify-postbox, any change to chat switching, composer, messages, replies, media, voice, sync, search, archive, updater, arrival latency or the control pipe, and any claim that a Postbox feature works or that a release shipped.
---

# Verify Postbox

Postbox is a single-user Windows desktop app. The window is a GPU-rendered GPUI shell, the tray of user-visible state sits in an embedded SQLite store, and a companion CLI (`postboxctl`) drives the running app over a per-user control channel. This skill proves behavior on the artifact that ships, not on a proxy.

A fresh launch with no remembered geometry opens **maximized by default**, from `1240x820` restore bounds. That is the state a user meets, so start every screenshot and drive from it.

## VPS workflow (GitHub CI only)

Postbox is a Rust workspace. **Never run `cargo`, `rustc`, `rustfmt` or `rustup` on this VPS.** Builds and tests run only on GitHub-hosted runners. The repo ships on the `fast` lane: small verified commits go straight to `main`, and a green `ci.yml` publishes the release.

Every GitHub read below is a **cached REST** `gh api` call. Do not poll with GraphQL (`gh pr view`), do not sit in a `gh run watch` loop, and check no more often than **every 5 minutes** (`~/.local/share/vstack/tools/gh-wrapper/wait-checks valentinyeo/postbox-rs <pr>`, or `agent-loop start --every 5m ...`).

1. Commit and push the small change to `main`. Keep the pushed commit hash.

   ```sh
   HEAD_SHA=$(git rev-parse HEAD)
   ```

2. Read the checks for that exact `headSha`, never "the newest run":

   ```sh
   gh api "repos/valentinyeo/postbox-rs/commits/$HEAD_SHA/check-runs" > "$PROOF_DIR/check-runs.json"
   gh api "repos/valentinyeo/postbox-rs/commits/$HEAD_SHA/check-runs" \
     --jq '.check_runs[] | [.name, .status, .conclusion] | @tsv'
   ```

   Every `check_run` must have `head_sha` equal to `$HEAD_SHA` and `conclusion: success`. All three jobs must read `success`: `core-linux` (`node --test crash-worker/src/index.test.mjs`, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`), `desktop-windows` (`cargo test --workspace`, `cargo clippy -p postbox-app --features desktop -- -D warnings`, `cargo test -p postbox-ui --features desktop-test`), and `release-windows`. Each job is capped at `timeout-minutes: 18`, and `release-windows` declares `needs: [core-linux, desktop-windows]`, so a red test never publishes.

3. Verify the published release for the tag `v0.1.<run_number>`:

   ```sh
   gh api repos/valentinyeo/postbox-rs/releases/latest > "$PROOF_DIR/release.json"
   gh api repos/valentinyeo/postbox-rs/releases/latest \
     --jq '.tag_name, (.assets[] | [.name, .size, .digest] | @tsv)'
   ```

   The x64 release must carry `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`. `SHA256SUMS.txt` lists two lines, the zip and the installer. `update.json` carries `version`, `tag`, `tag_name`, `asset`, `sha256`, `size`, `body` and one entry in `assets` whose `digest` is `sha256:<hash>`.

4. Cross-check the digests. Two ways, and the cheap one is usually enough.

   **Manifest and digest cross-check (manifest files only):**

   ```sh
   gh release download <TAG> --repo valentinyeo/postbox-rs \
     --pattern SHA256SUMS.txt --pattern update.json --dir "$PROOF_DIR/release"
   cd "$PROOF_DIR/release"
   python3 - <<'PY'
   import json
   su = dict(l.split()[::-1] for l in open("SHA256SUMS.txt") if l.strip())
   up = json.load(open("update.json"))
   print("sums:", su)
   print("update.json:", up["sha256"], up["assets"][0]["digest"], up["size"])
   assert su["postbox-windows-x64.zip"] == up["sha256"] == up["assets"][0]["digest"].removeprefix("sha256:")
   PY
   ```

   Compare four things: the `SHA256SUMS.txt` line for `postbox-windows-x64.zip`, `update.json` `sha256`, `update.json` `assets[0].digest`, and the GitHub release asset `size` plus `digest` from step 3. All four must agree, and the asset `size` must equal `update.json` `size`.

   **Full `sha256sum -c` check.** It only works when every file named in the manifest is present in the same directory, so download the payload too:

   ```sh
   gh release download <TAG> --repo valentinyeo/postbox-rs \
     --pattern postbox-windows-x64.zip --pattern postbox-setup-x64.exe \
     --pattern SHA256SUMS.txt --pattern update.json --dir "$PROOF_DIR/release"
   cd "$PROOF_DIR/release" && sha256sum -c SHA256SUMS.txt
   ```

   Running `sha256sum -c SHA256SUMS.txt` after fetching only `SHA256SUMS.txt` and `update.json` fails with `FAILED open or read` for both entries. That is the missing payload, not a bad release.

5. The `arm64.yml` workflow triggers on a completed **`ci` run for a `main` push**, not on a pushed `v*` tag, and uploads `postbox-windows-arm64.zip` and `SHA256SUMS-arm64.txt` to the same tag:

   ```sh
   gh api "repos/valentinyeo/postbox-rs/actions/workflows/arm64.yml/runs?per_page=3" \
     --jq '.workflow_runs[] | [.head_sha, .status, .conclusion] | @tsv'
   gh release download <TAG> --repo valentinyeo/postbox-rs \
     --pattern SHA256SUMS-arm64.txt --dir "$PROOF_DIR/release"
   ```

   A tag pushed directly has no ARM64 assets, because no `ci` run completed for a `main` push. Say that instead of calling the release broken.

6. Only re-run a job, never re-push a cosmetic change, when the failure is infrastructure. A failing test at your head is a real failure.

## Live arrival latency (VPS or Windows)

`.claude/skills/verify-postbox/scripts/measure-arrival-latency.py` measures real end-to-end message arrival over HTTPS against the live Hub. It needs no build and no desktop session, so it runs from this VPS.

```sh
.claude/skills/verify-postbox/scripts/measure-arrival-latency.py --channels whatsapp,slack
```

Flags:

- `--channels whatsapp,slack` picks the providers to probe.
- `--max-wa-ms <ms>` and `--max-slack-ms <ms>` fail the run (exit 1) when `total_to_visible_ms` exceeds the budget.
- `--skip-chats-check` skips the `/v1/wazig/chats` health calls.
- `--keep` leaves the probe messages in place instead of deleting them.
- `--key-file <path>` reads the Hub bearer token from a file; `POSTBOX_HUB_TOKEN` in the environment wins over it and over the default SSH read.

**Targets are Valentin's private self-DMs only.** WhatsApp is the `personal -> business` cross-account delivery (`personal:447457416764@s.whatsapp.net` sending to `business:447771888904@s.whatsapp.net`); Slack is the private self-DM `T05GVE0N9FX/D05RRSWQ3PE`. Nothing else is touched, and every probe message is deleted afterwards through `/v1/wazig/delete`.

The JSON report carries `chats_checks` (per-provider `/v1/wazig/chats` status code and elapsed ms), and one probe object per channel with `sse_arrival_ms`, `first_messages_fetch_ms`, `fetch_attempts`, `total_to_visible_ms`, `send_ack_ms` and `cleanup`. Save it:

```sh
.claude/skills/verify-postbox/scripts/measure-arrival-latency.py \
  --channels whatsapp,slack > "$PROOF_DIR/arrival-latency.json"
```

**What it proves:** the real upstream bridge, the Hub SSE emitter, the Hub REST message and chat-list endpoints, and the network path a Windows client travels. A regression in Hub arrival speed or chat-list health shows up here in seconds.

**What it cannot prove:** the local SQLite commit and the GPUI paint inside `postbox.exe`. Those need a Windows host with the window up, as the Launch and Drive sections describe.

## Launch (Windows / GitHub-hosted runner only)

Postbox needs a Windows host with a GPU-accelerated desktop session. A Linux container can run the headless path (`cargo run -p postbox-app` without `--features desktop` prints one `(headless check)` line) but cannot prove the window.

Build once, then launch from a disposable data directory so no run touches `%LOCALAPPDATA%\Postbox`:

```pwsh
cargo build --release -p postbox-app --features desktop
cargo build --release -p postbox-ctl
$Temp = Join-Path $env:TEMP "postbox-verify-$PID"
New-Item -ItemType Directory -Force -Path $Temp | Out-Null
$env:LOCALAPPDATA = $Temp
$Proc = Start-Process -PassThru -FilePath "target\release\postbox.exe" -ArgumentList @(
  "--db", (Join-Path $Temp "postbox.db"),
  "--keymap", (Join-Path $Temp "keymap.json"),
  "--hub-url", "http://127.0.0.1:8080",
  "--allow-loopback"
)
$Proc.Id | Out-File "$Temp/pid.txt"
```

**Postbox has no `--data-dir` flag.** Isolation comes from the environment plus two path flags:

- `--db` moves only the SQLite store, `postbox.db`, with its `-wal` and `-shm` siblings.
- `--keymap` moves only `keymap.json`.
- `$env:LOCALAPPDATA = $Temp` (Windows) or `XDG_DATA_HOME=$Temp` (Unix) is what isolates everything else: the `hub-media` cache, `updater.log`, the `exit-records.jsonl` crash records, pending crash uploads, and the Unix control socket. Without it those still land in the real per-user data directory.
- Staged update files (`postbox.exe.staged`, `postbox.exe.staged.exe`, `postbox.exe.old`) always land beside `postbox.exe` in `install_dir`, so no environment variable moves them. Expect them there after an update run, and delete them by name.

`--hub-url` points the app at a local Hub stub and implies loopback is allowed; `--allow-loopback` states it explicitly. With no reachable Hub the app still opens and shows the `#hub-status-card` setup card, which is enough for every offline feature.

For a quick smoke that never commits a store anywhere, use `--in-memory` instead of `--db`, and add `--no-os-integration`:

```pwsh
Start-Process -PassThru -FilePath "target\release\postbox.exe" -ArgumentList @(
  "--in-memory", "--no-os-integration", "--hub-url", "http://127.0.0.1:8080"
)
```

Ready means one of:

- The window is open, maximized, without `--window-state` on a fresh profile, and the header names the active view. There is no toolbar.
- `postboxctl.exe status` answers. This needs the control server, so it needs a launch **without** `--no-os-integration`.

```pwsh
target\release\postboxctl.exe --timeout 5000 status
```

**Isolation boundaries.** Postbox owns two Windows resources per user:

- The single-instance mutex `Local\postbox-single-<user>`. A second launch forwards its `postbox://` URL to the first and exits with `Postbox is already running; handed the request over.`
- The control pipe `\\.\pipe\postbox-control-<user>` and the link pipe `\\.\pipe\postbox-link-<user>`. The app always binds the per-user names; `--pipe` only moves the *client*. On Unix targets the same channel is a socket at `<data dir>/control-<user>.sock`, so `XDG_DATA_HOME` moves it.

So:

- `--no-os-integration` skips registry registration, the single-instance guard, both pipes and the control server. Use it on a machine where a real Postbox is running.
- `--no-os-integration` also removes `postboxctl`. Drive those runs from the window, or from the GPUI tests below.
- To drive `postboxctl` without touching a live install, use a separate Windows user profile or an ephemeral `windows-latest` runner. Never point a verification run at a colleague's live Postbox.

Teardown: kill the exact PID you started (`Stop-Process -Id (Get-Content "$Temp/pid.txt")`), then delete `$Temp`. Never kill by process name.

## Doctor

Run this before the first drive, after a failed drive, and whenever the app answers but looks stale.

**From the VPS, against CI and the release.** Read-only, no Rust, cached REST only:

```sh
HEAD_SHA=$(git rev-parse HEAD)
gh api "repos/valentinyeo/postbox-rs/commits/$HEAD_SHA/check-runs" \
  --jq '.check_runs[] | [.name, .status, .conclusion] | @tsv'
gh api repos/valentinyeo/postbox-rs/releases/latest \
  --jq '.tag_name, (.assets[] | [.name, .size, .digest] | @tsv)'
```

Require a `success` conclusion on `core-linux`, `desktop-windows` and `release-windows` for `$HEAD_SHA`. A release whose `release-windows` job has no `core-linux`/`desktop-windows` dependency in the workflow at that tag is a pre-gate release: say so rather than calling it proven.

**On Windows or a runner, with the app up.**

```pwsh
target\release\postboxctl.exe status
```

Line 1 is:

```text
Postbox <version> | view <view_key>|<label>|<hub_status> | fps <n> | RAM <mb> MB (private <mb> MB) | GPU <mb> MB | outbox <n> | frames <n>
```

Line 2 appears only when a chat is selected: `selected <provider>/<account>/<id>`.

Require:

- `version` is the build you launched, not a stale install.
- `<view_key>` is the view key you selected, `<label>` its human label, and `<hub_status>` is one of `connected`, `connecting`, `not-configured`, `error`.
- `frames` is non-zero and rising between two calls a second apart. A window that never rendered reports `0`.
- RAM is bounded. Idle is under 65 MB working set on the seeded 320-chat inbox; a run over 200 MB is a leak, not a slow test.
- `outbox` is `0` on the settled path. A non-zero value that never drains is the offline queue, not a pass.

**Offline parser check, no app needed.**

```pwsh
target\release\postboxctl.exe --dry-run status
target\release\postboxctl.exe --dry-run archive C02
target\release\postboxctl.exe --dry-run chats --provider slack --all --limit 5
```

Each prints one request JSON line and sends nothing. Exit code 2 means the command line did not parse, and stderr names the bad token.

## Drive

Every command below is literal. Run `cargo` only on a GitHub-hosted `windows-latest` runner or a Windows dev box.

| What changed | Targeted test on Windows | Full CI gate |
| --- | --- | --- |
| Nothing yet, first look | `cargo test --workspace` | `core-linux` + `desktop-windows` + `release-windows` |
| Composer, sidebar, rail, palette keys | `cargo test -p postbox-ui --features desktop-test chat_list_shortcuts_fire_in_desktop_mode` | `core-linux` + `desktop-windows` + `release-windows` |
| Composer auto-focus and draft caret (PORU-45) | `cargo test -p postbox-ui --features desktop-test clicking_chat_rows_leaves_the_caret_at_the_end_of_each_draft` | same |
| Slack thread `@mention` autocomplete (PORU-55) | `cargo test -p postbox-ui --features desktop-test slack_thread_composer_mention_popup_tab_enter_click_and_escape` | same |
| Hover Delete on your own messages (PORU-55) | `cargo test -p postbox-ui --features desktop-test your_own_rows_offer_delete_in_the_timeline_and_the_thread` | same |
| Photo lightbox zoom, pan and download (PORU-51/52) | `cargo test -p postbox-ui --features desktop-test lightbox_zoom_pan_and_download` | same |
| Video resize, fullscreen and WASAPI clock (PORU-50/52) | `cargo test -p postbox-ui --features desktop-test control_bar_resizes_fullscreens_downloads_and_opens_externally` | same |
| Long voice transcripts (PORU-48) | `cargo test -p postbox-ui --features desktop-test m4_transcripts_expand_up_to_four_minutes_and_collapse_beyond` | same |
| Archive advance and undo (PORU-47) | `cargo test -p postbox-ui --features desktop-test ctrl_e_in_the_composer_opens_the_next_chat_down_and_ctrl_z_brings_the_chat_back` | same |
| Live SSE sync under slow I/O (PORU-46/56) | `cargo test -p postbox-app stalled_delete_and_outbox_send_do_not_block_live_business_messages` | same |
| Live arrival latency | `.claude/skills/verify-postbox/scripts/measure-arrival-latency.py --channels whatsapp,slack` | same |
| Message bubbles, replies, Slack threads | `cargo test -p postbox-ui --features desktop-test hover_reply_button_targets_the_message_and_the_preview_cancels_it` | same |
| Reactions | `cargo test -p postbox-ui --features desktop-test per_message_reaction_controls_use_the_clicked_message` | same |
| Video thumbnails and the player | `cargo test -p postbox-ui --features desktop-test double_click_opens_player_and_f11_escape_space_mute_scrub_all_work` | same |
| Voice pill, playback bar, recording strip | `cargo test -p postbox-ui --features desktop-test m4_voice_bar_controls_work_from_another_chat` | same |
| Dictation | `cargo test -p postbox-ui --features desktop-test m5_real_composer_cursor_interims_final_and_meter_lifecycle` | same |
| Archive, pins, archive forever | `cargo test -p postbox-ui --features desktop-test chat_menu_archive_forever_keeps_the_chat_archived_through_new_messages` | same |
| Updater, pill, atomic relaunch | `cargo test -p postbox-ui --features desktop-test restart_to_update_swaps_the_binary_atomically_and_relaunches` | same |
| Control channel and `postboxctl` | `cargo test -p postbox-ctl` | same |
| Sync, Hub wire, SSE, outbox, FTS5 | `cargo test -p postbox-e2e --test tier1_feature_coverage` | same |
| Boundary and corner cases | `cargo test -p postbox-e2e --test tier2_boundary_corner` | same |
| Two features interacting | `cargo test -p postbox-e2e --test tier3_pairwise_combos` | same |
| Real-size inbox, crash recovery, release swap | `cargo test -p postbox-e2e --test tier4_real_world_workloads` | same |
| Lint or formatting only | `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` | same |

Single test names run with `cargo test -p <crate> --features desktop-test <test_name>` and a trailing substring is enough. The four `postbox-e2e` tiers are the integration ladder; the default feature set is `m8-full`, so no feature flag is needed. Tests in `crates/postbox-app/src/sync.rs` and `crates/postbox-hub` take no `--features desktop-test`; run `cargo test -p postbox-app` or `cargo test -p postbox-hub`.

**Real `postboxctl` commands against a live app:**

```pwsh
target\release\postboxctl.exe status
target\release\postboxctl.exe chats
target\release\postboxctl.exe chats --provider whatsapp --limit 10
target\release\postboxctl.exe chats --archived
target\release\postboxctl.exe chats --archived --all
target\release\postboxctl.exe view all
target\release\postboxctl.exe view slack:T01
target\release\postboxctl.exe select C02 --provider slack --account T01
target\release\postboxctl.exe messages --limit 20
target\release\postboxctl.exe messages C02 --limit 5
target\release\postboxctl.exe search "two words"
target\release\postboxctl.exe theme amoled
target\release\postboxctl.exe font 130
target\release\postboxctl.exe archive C02
target\release\postboxctl.exe unarchive C02
target\release\postboxctl.exe archive-many a b
target\release\postboxctl.exe archive-many a --unarchive
target\release\postboxctl.exe --pipe <PATH> --timeout 5000 status
```

`chats` prints `provider<TAB>account<TAB>id<TAB>title-or-preview`. `messages` prints `chat_id<TAB>id<TAB>sender<TAB>body`. `theme` accepts `zinc`, `dark`, `zincdark`, `amoled`, `light`. `font` takes `60..160`.

`view` accepts `"all"` or `<provider>:<account_id>`, for example `all`, `whatsapp:personal`, `slack:T01`. A bare `inbox` or `whatsapp` is **not** a view: against a live app it returns `no such view: inbox` and exits 1. The old help text still lists provider names; trust the app, not the usage line.

`chats --archived` lists only archived chats. `chats --all` drops the archived filter and returns inbox and archived rows together. `chats --archived --all` therefore behaves like `--all`.

A transport failure prints the message and the endpoint it tried, then exits 1. A bad command line exits 2.

**Targeted GPUI desktop tests, one per user path:** the table above names the entry test for each area. Run the whole desktop suite with `cargo test -p postbox-ui --features desktop-test` before calling a UI area done.

**The `postbox-e2e` ladder:** `cargo test -p postbox-e2e --test tier1_feature_coverage` through `tier4_real_world_workloads`. Tier 1 covers one feature per assertion, tier 2 the boundaries, tier 3 two features at once, tier 4 the real-size inbox (320 chats, 6,704 messages, 638 images, 319 voice notes).

## Feature Map

Read [features/README.md](./features/README.md) first, then the page for the area you touched. Every test name in the map is a real `#[gpui_kit::test]` in `crates/postbox-ui/src/desktop*.rs` or a real test in `crates/postbox-e2e/tests/`.

| Feature | Covers | Page |
| --- | --- | --- |
| Chat switching and composer | Sidebar rows, view rail, `Ctrl+K`, `Ctrl+1..9`, composer focus and caret, draft auto-focus, `+` menu, `@mention` and `:shortcode:` popups, drag and drop, emoji and GIF pickers, `Ctrl+E` archive-advance with `Ctrl+Z` undo | [chat-switching-and-composer.md](./features/chat-switching-and-composer.md) |
| Messages, replies and media | Bubbles, long URL wrapping, hover Reply, hover Delete, reply preview, Slack threads, reactions, Hub send errors, photo lightbox, inline video | [messages-replies-and-media.md](./features/messages-replies-and-media.md) |
| Voice notes and playback | In-chat voice pill, top playback bar, recording strip, inline raw transcripts, speed cycler, `Ctrl+D` dictation | [voice-notes-and-playback.md](./features/voice-notes-and-playback.md) |
| Sync, search and archive | Hub `/v1/wazig/*` REST and SSE, non-blocking live sync, FTS5 search, archive advance and undo, outbox retries, live arrival latency | [sync-search-and-archive.md](./features/sync-search-and-archive.md) |
| Updater and control pipe | Release check on focus and every 2 minutes, SHA-256 verify, `Update v0.1.xxx` pill, maximized relaunch, `postboxctl` channel | [updater-and-control-pipe.md](./features/updater-and-control-pipe.md) |

## Evidence

Write every artifact under `$PROOF_DIR` and keep it after cleanup.

| Artifact | File | What it proves |
| --- | --- | --- |
| CI verdict | `$PROOF_DIR/check-runs.json` | every check run for `$HEAD_SHA` reads `conclusion: success` |
| Release listing | `$PROOF_DIR/release.json` | the tag carries the four x64 assets with `size` and `digest`, and the arm64 pair |
| Release checksums | `$PROOF_DIR/release/SHA256SUMS.txt`, `$PROOF_DIR/release/update.json` | the zip hash matches `sha256`, `assets[0].digest` and the release asset digest |
| Arrival latency | `$PROOF_DIR/arrival-latency.json` | per-channel `sse_arrival_ms`, `total_to_visible_ms`, `chats_checks` and `cleanup` from the live Hub |
| Control transcript | `$PROOF_DIR/postboxctl/*.jsonl` | one line per command with the request line and the response line |
| Test logs | `$PROOF_DIR/tests/<name>.log` | the exact `cargo test` command, stdout, stderr and the exit code |
| Window proof | `$PROOF_DIR/window.png` | the rendered maximized window with the header and view visible |

Record the `postboxctl` transcript by tee-ing both streams while keeping the exit code:

```pwsh
$out = & target\release\postboxctl.exe status 2>&1
$code = $LASTEXITCODE
@{ cmd = "status"; exit = $code; output = ($out -join "`n") } |
  ConvertTo-Json -Compress | Add-Content "$PROOF_DIR/postboxctl/session.jsonl"
```

**What each kind of proof actually covers.** Be explicit in the report, because the two are not interchangeable:

- Bounded headless proof, on any runner: the GPUI desktop tests (`--features desktop-test`), the four `postbox-e2e` tiers, `postboxctl --dry-run`, the Linux `core-linux` job, and the arrival latency script. These prove logic, layout math, state transitions, wire formats, the control protocol and Hub arrival speed. They do not prove pixels on a real GPU, Media Foundation decode, WASAPI output, the local SQLite commit or a GPUI paint, or an updater relaunch on Windows.
- Native Windows proof, `windows-latest` or a Windows dev box: `desktop-windows` (the desktop suite plus the app build), the release artifacts, `postboxctl status` on a live window, and a real GPUI window. Only this tier proves DXVA video, WASAPI playback, Deepgram over the WASAPI microphone, and the `restart-to-update` relaunch that swaps `postbox.exe` on disk.

A change that touches GPU rendering, Media Foundation, WASAPI or the updater needs native Windows proof. A change to a store query, a wire payload or a keymap does not. Arrival latency is the one user-visible speed claim the VPS can prove end to end, and only up to the Hub's REST response.

## Cleanup

1. Read the PID you wrote at launch and stop only that process. Never use `Stop-Process -Name postbox` or `taskkill /IM postbox.exe`.

   ```pwsh
   $id = Get-Content "$Temp/pid.txt"
   Stop-Process -Id $id -ErrorAction SilentlyContinue
   ```

2. Remove the disposable directory, its store, its WAL and SHM files, its keymap override, its `hub-media` cache, its `updater.log`, its `exit-records.jsonl` and any crash staging. That covers everything you isolated by setting `$env:LOCALAPPDATA = $Temp` (or `XDG_DATA_HOME`) plus `--db` and `--keymap`.
3. Staged update files are the exception. `postbox.exe.staged`, `postbox.exe.staged.exe` and `postbox.exe.old` sit in `install_dir` beside the live binary, no environment variable moves them, and a run that tested the updater leaves them there. Delete them by exact name in the *build output directory* you launched from, never in a real install.
4. On Linux targets, remove the per-user control socket if the run created one: `<data dir>/control-<user>.sock`. With `XDG_DATA_HOME` set, it lives under `$Temp`.
5. Confirm the evidence survived:

   ```pwsh
   Get-ChildItem $PROOF_DIR -Recurse | Measure-Object | Select-Object -ExpandProperty Count
   ```

   A non-zero count, with `check-runs.json` and `release.json` present, is the pass. Cleanup removes instances and scratch state, never the proof.
6. For the `fast` lane, leave the `$PROOF_DIR` artifacts linked in the ticket comment or the PR comment, and post the proof link on the Postbox ticket before moving it to Done.

Run `/maintain-verification-skill` when the feature map and the code drift apart: renamed tests, moved shortcuts, a new provider, or a page that no longer matches what the app does.
