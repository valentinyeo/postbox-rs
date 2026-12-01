---
name: verify-postbox
description: Prove a Postbox change the way the user meets it. Postbox is a Windows GPUI desktop messaging client (postbox.exe) with a companion control CLI (postboxctl.exe) and GitHub-hosted CI that publishes the Windows x64 release. Use for /verify-postbox, any change to chat switching, composer, messages, replies, media, voice, sync, search, archive, updater or the control pipe, and any claim that a Postbox feature works or that a release shipped.
---

# Verify Postbox

Postbox is a single-user Windows desktop app. The window is a GPU-rendered GPUI shell, the tray of user-visible state sits in an embedded SQLite store, and a companion CLI (`postboxctl`) drives the running app over a per-user control channel. This skill proves behavior on the artifact that ships, not on a proxy.

## VPS workflow (GitHub CI only)

Postbox is a Rust workspace. **Never run `cargo`, `rustc`, `rustfmt` or `rustup` on this VPS.** Builds and tests run only on GitHub-hosted runners. The repo ships on the `fast` lane: small verified commits go straight to `main`, and a green `ci.yml` publishes the release.

1. Commit and push the small change to `main`. Keep the pushed commit hash.
2. Find the run for that exact `headSha`, never "the newest run":

   ```sh
   git rev-parse HEAD
   gh run list --workflow=ci.yml --branch main --limit 5 \
     --json databaseId,headSha,status,conclusion,createdAt
   ```

3. Watch it, then read the verdict and its jobs:

   ```sh
   gh run watch <RUN_ID> --exit-status
   gh run view <RUN_ID> --json headSha,status,conclusion,jobs > "$PROOF_DIR/ci-run.json"
   ```

   The SHA in `ci-run.json` must equal `git rev-parse HEAD`. All three jobs must read `success`: `core-linux` (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, plus `node --test crash-worker/src/index.test.mjs`), `desktop-windows` (`cargo test --workspace`, `cargo clippy -p postbox-app --features desktop -- -D warnings`, `cargo test -p postbox-ui --features desktop-test`), and `release-windows`. Each job is capped at `timeout-minutes: 18`, and `release-windows` declares `needs: [core-linux, desktop-windows]`, so a red test never publishes.

4. Verify the published release assets for the tag `v0.1.<run_number>`:

   ```sh
   gh release view <TAG> --repo valentinyeo/postbox-rs \
     --json tagName,assets > "$PROOF_DIR/release.json"
   gh release download <TAG> --repo valentinyeo/postbox-rs \
     --pattern SHA256SUMS.txt --pattern update.json --dir "$PROOF_DIR/release"
   cd "$PROOF_DIR/release" && sha256sum -c SHA256SUMS.txt
   ```

   The x64 release must carry `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`. `SHA256SUMS.txt` lists two lines, the zip and the installer. `update.json` carries `version`, `tag`, `tag_name`, `asset`, `sha256`, `size`, `body` and one entry in `assets` whose `digest` is `sha256:<hash>`; that hash and the `SHA256SUMS.txt` line for the zip must match. The `arm64.yml` workflow then runs off the completed `ci` run and uploads `postbox-windows-arm64.zip` and `SHA256SUMS-arm64.txt` to the same tag:

   ```sh
   gh run list --workflow=arm64.yml --limit 3 --json databaseId,headSha,status,conclusion
   gh release download <TAG> --repo valentinyeo/postbox-rs \
     --pattern SHA256SUMS-arm64.txt --dir "$PROOF_DIR/release"
   ```

5. Only re-run a job, never re-push a cosmetic change, when the failure is infrastructure. A failing test at your head is a real failure.

## Launch (Windows / GitHub-hosted runner only)

Postbox needs a Windows host with a GPU-accelerated desktop session. A Linux container can run the headless path (`cargo run -p postbox-app` without `--features desktop` prints one `(headless check)` line) but cannot prove the window.

Build once, then launch from a disposable data directory so no run touches `%LOCALAPPDATA%\Postbox`:

```pwsh
cargo build --release -p postbox-app --features desktop
cargo build --release -p postbox-ctl
$Temp = Join-Path $env:TEMP "postbox-verify-$PID"
New-Item -ItemType Directory -Force -Path $Temp | Out-Null
$Proc = Start-Process -PassThru -FilePath "target\release\postbox.exe" -ArgumentList @(
  "--db", (Join-Path $Temp "postbox.db"),
  "--keymap", (Join-Path $Temp "keymap.json"),
  "--hub-url", "http://127.0.0.1:8080",
  "--allow-loopback"
)
$Proc.Id | Out-File "$Temp/pid.txt"
```

`--db` moves the SQLite store. `--keymap` moves the keymap override file. `--hub-url` points the app at a local Hub stub and implies loopback is allowed; `--allow-loopback` states it explicitly. With no reachable Hub the app still opens and shows the `hub_not_configured` setup card, which is enough for every offline feature.

For a quick smoke that never commits a store anywhere, use `--in-memory` instead of `--db`, and add `--no-os-integration`:

```pwsh
Start-Process -PassThru -FilePath "target\release\postbox.exe" -ArgumentList @(
  "--in-memory", "--no-os-integration", "--hub-url", "http://127.0.0.1:8080"
)
```

Ready means one of:

- The window is open and the header names the active view. There is no toolbar.
- `postboxctl.exe status` answers. This needs the control server, so it needs a launch **without** `--no-os-integration`.

```pwsh
target\release\postboxctl.exe --timeout 5000 status
```

**Isolation boundaries.** Postbox owns two Windows resources per user:

- The single-instance mutex `Local\postbox-single-<user>`. A second launch forwards its `postbox://` URL to the first and exits with `Postbox is already running; handed the request over.`
- The control pipe `\\.\pipe\postbox-control-<user>` and the link pipe `\\.\pipe\postbox-link-<user>`. The app always binds the per-user names; `--pipe` only moves the *client*. On Unix targets the same channel is a socket at `<data dir>/control-<user>.sock`.

So:

- `--no-os-integration` skips registry registration, the single-instance guard, both pipes and the control server. Use it on a machine where a real Postbox is running.
- `--no-os-integration` also removes `postboxctl`. Drive those runs from the window, or from the GPUI tests below.
- To drive `postboxctl` without touching a live install, use a separate Windows user profile or an ephemeral `windows-latest` runner. Never point a verification run at a colleague's live Postbox.

Teardown: kill the exact PID you started (`Stop-Process -Id (Get-Content "$Temp/pid.txt")`), then delete `$Temp`. Never kill by process name.

## Doctor

Run this before the first drive, after a failed drive, and whenever the app answers but looks stale.

**From the VPS, against CI and the release.** Read-only, no Rust:

```sh
git rev-parse HEAD
gh run view <RUN_ID> --json headSha,status,conclusion,jobs \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["headSha"], d["status"], d["conclusion"]); [print(j["name"], j["conclusion"]) for j in d["jobs"]]'
gh release view <TAG> --repo valentinyeo/postbox-rs --json assets
```

Require `headSha` == `git rev-parse HEAD`, `conclusion` == `success`, and every job `success`. A release whose `release-windows` job has no `core-linux`/`desktop-windows` dependency in the workflow at that tag is a pre-gate release: say so rather than calling it proven.

**On Windows or a runner, with the app up.**

```pwsh
target\release\postboxctl.exe status
```

Read the line as `Postbox <version> | view <view> | fps <n> | RAM <mb> MB (private <mb> MB) | GPU <mb> MB | outbox <n> | frames <n>`. Require:

- `version` is the build you launched, not a stale install.
- `view` is the view you selected.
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

Single test names run with `cargo test -p <crate> --features desktop-test <test_name>` and a trailing substring is enough. The four `postbox-e2e` tiers are the integration ladder; the default feature set is `m8-full`, so no feature flag is needed.

**Real `postboxctl` commands against a live app:**

```pwsh
target\release\postboxctl.exe status
target\release\postboxctl.exe chats
target\release\postboxctl.exe chats --provider whatsapp --limit 10
target\release\postboxctl.exe chats --archived --all
target\release\postboxctl.exe view inbox
target\release\postboxctl.exe view whatsapp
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

`chats` prints `provider<TAB>account<TAB>id<TAB>title-or-preview`. `messages` prints `chat_id<TAB>id<TAB>sender<TAB>body`. `theme` accepts `zinc`, `dark`, `zincdark`, `amoled`, `light`. `font` takes `60..160`. `view` accepts a view id or `inbox`, `whatsapp`, `slack`, `telegram`, `signal`. A transport failure prints the message and the endpoint it tried, then exits 1. A bad command line exits 2.

**Targeted GPUI desktop tests, one per user path:** the table above names the entry test for each area. Run the whole desktop suite with `cargo test -p postbox-ui --features desktop-test` before calling a UI area done.

**The `postbox-e2e` ladder:** `cargo test -p postbox-e2e --test tier1_feature_coverage` through `tier4_real_world_workloads`. Tier 1 covers one feature per assertion, tier 2 the boundaries, tier 3 two features at once, tier 4 the real-size inbox (320 chats, 6,704 messages, 638 images, 319 voice notes).

## Feature Map

Read [features/README.md](./features/README.md) first, then the page for the area you touched. Every test name in the map is a real `#[gpui_kit::test]` in `crates/postbox-ui/src/desktop*.rs` or a real test in `crates/postbox-e2e/tests/`.

| Feature | Covers | Page |
| --- | --- | --- |
| Chat switching and composer | Sidebar rows, view rail, `Ctrl+K`, `Ctrl+1..9`, composer focus and caret, drag and drop, emoji and GIF pickers | [chat-switching-and-composer.md](./features/chat-switching-and-composer.md) |
| Messages, replies and media | Bubbles, long URL wrapping, hover Reply, reply preview, Slack threads, reactions, inline video | [messages-replies-and-media.md](./features/messages-replies-and-media.md) |
| Voice notes and playback | In-chat voice pill, top playback bar, recording strip, transcripts, `Ctrl+D` dictation | [voice-notes-and-playback.md](./features/voice-notes-and-playback.md) |
| Sync, search and archive | Hub `/v1/wazig/*` REST and SSE, FTS5 search, WhatsApp and local archive, outbox retries | [sync-search-and-archive.md](./features/sync-search-and-archive.md) |
| Updater and control pipe | Release check on focus and every 2 minutes, SHA-256 verify, `Update v0.1.xxx` pill, atomic relaunch, `postboxctl` channel | [updater-and-control-pipe.md](./features/updater-and-control-pipe.md) |

## Evidence

Write every artifact under `$PROOF_DIR` and keep it after cleanup.

| Artifact | File | What it proves |
| --- | --- | --- |
| CI verdict | `$PROOF_DIR/ci-run.json` | `headSha` equals `git rev-parse HEAD`, `conclusion` is `success`, all three jobs `success` |
| Release listing | `$PROOF_DIR/release.json` | the tag carries the four x64 assets and the arm64 pair |
| Release checksums | `$PROOF_DIR/release/SHA256SUMS.txt`, `$PROOF_DIR/release/update.json` | the zip hash matches on both files and `sha256sum -c` exits 0 |
| Control transcript | `$PROOF_DIR/postboxctl/*.jsonl` | one line per command with the request line and the response line |
| Test logs | `$PROOF_DIR/tests/<name>.log` | the exact `cargo test` command, stdout, stderr and the exit code |
| Window proof | `$PROOF_DIR/window.png` | the rendered window with the header and view visible |

Record the `postboxctl` transcript by tee-ing both streams while keeping the exit code:

```pwsh
$out = & target\release\postboxctl.exe status 2>&1
$code = $LASTEXITCODE
@{ cmd = "status"; exit = $code; output = ($out -join "`n") } |
  ConvertTo-Json -Compress | Add-Content "$PROOF_DIR/postboxctl/session.jsonl"
```

**What each kind of proof actually covers.** Be explicit in the report, because the two are not interchangeable:

- Bounded headless proof, on any runner: the GPUI desktop tests (`--features desktop-test`), the four `postbox-e2e` tiers, `postboxctl --dry-run`, and the Linux `core-linux` job. These prove logic, layout math, state transitions, wire formats and the control protocol. They do not prove pixels on a real GPU, Media Foundation decode, WASAPI output or an updater relaunch on Windows.
- Native Windows proof, `windows-latest` or a Windows dev box: `desktop-windows` (the desktop suite plus the app build), the release artifacts, `postboxctl status` on a live window, and a real GPUI window. Only this tier proves DXVA video, WASAPI playback, Deepgram over the WASAPI microphone, and the `restart-to-update` relaunch that swaps `postbox.exe` on disk.

A change that touches GPU rendering, Media Foundation, WASAPI or the updater needs native Windows proof. A change to a store query, a wire payload or a keymap does not.

## Cleanup

1. Read the PID you wrote at launch and stop only that process. Never use `Stop-Process -Name postbox` or `taskkill /IM postbox.exe`.

   ```pwsh
   $id = Get-Content "$Temp/pid.txt"
   Stop-Process -Id $id -ErrorAction SilentlyContinue
   ```

2. Remove the disposable directory, its store, its WAL and SHM files, its keymap override, its `hub-media` cache and any staged update. Removing `$Temp` covers all of it because every path was rooted there.
3. On Linux targets, remove the per-user control socket if the run created one: `<data dir>/control-<user>.sock`.
4. Confirm the evidence survived:

   ```pwsh
   Get-ChildItem $PROOF_DIR -Recurse | Measure-Object | Select-Object -ExpandProperty Count
   ```

   A non-zero count, with `ci-run.json` and `release.json` present, is the pass. Cleanup removes instances and scratch state, never the proof.
5. For the `fast` lane, leave the `$PROOF_DIR` artifacts linked in the ticket comment or the PR comment, and post the proof link on the Postbox ticket before moving it to Done.

Run `/maintain-verification-skill` when the feature map and the code drift apart: renamed tests, moved shortcuts, a new provider, or a page that no longer matches what the app does.
