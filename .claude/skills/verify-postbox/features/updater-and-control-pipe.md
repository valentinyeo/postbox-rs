# Updater and control pipe

Postbox checks GitHub Releases for a newer version once after the first frame and then every two minutes, and again when the window regains focus after a cooldown. A newer release is downloaded, its SHA-256 is checked against the manifest, and a ready card plus a persistent `Update v0.1.xxx` pill appear in the header: `Esc` cannot dismiss the pill, and `Later` hides only the card for that version. Clicking restart swaps the binary atomically, relaunches maximized with the previous window geometry, and a bad hash fails closed with no ready card. The same process serves `postboxctl` over a per-user named pipe on Windows, or a Unix socket elsewhere.

## Sub-features

- **UP-1 Release check** runs once after the first frame, every two minutes after that, and again on focus once the cooldown has passed.
- **UP-2 SHA-256 verification** fails closed: a hash mismatch logs the failure and shows no ready card.
- **UP-3 Restart card and persistent pill** are separate surfaces. `Later` hides `update-ready-card` for that version, while `header-update-pill` labelled `Update <tag>` stays visible after both `Esc` and `Later`, and a strictly newer release re-prompts.
- **UP-4 Atomic relaunch** swaps the staged executable in, relaunches with `--update-relaunch`, restores the window geometry, and leaves a clean exit record.
- **UP-5 Offline quiet failure** swallows a background check that cannot reach GitHub and shows nothing.
- **UP-6 Control channel** serves `postboxctl` on `\\.\pipe\postbox-control-<user>` on Windows or `<data dir>/control-<user>.sock` elsewhere.
- **UP-7 Release artifacts** publish `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`, plus the ARM64 pair.
- **UP-8 Maximized default launch (PORU-53)** opens a fresh window maximized from `1240x820` restore bounds, and a remembered window reopens maximized on its own monitor.

## How to get to it (user POV)

- Launch the app and leave the window in front. The first check runs after the first frame.
- Bring the window to the front after a while to trigger a focus check.
- Watch the header for the `Update v0.1.xxx` pill and the ready card, then click restart, or click `Later`.
- Run `postboxctl.exe status` in a terminal while the app is running.
- Open the GitHub Release for the pushed tag to see the published assets.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: a Windows host or a GitHub-hosted runner, app launched without `--no-os-integration` so the control channel exists, `$env:LOCALAPPDATA` pointed at the disposable directory, and `postboxctl.exe status` answering. For the release paths, a published tag and its assets.

- **Confirm the app is live.** `target\release\postboxctl.exe status` reports the running `version`, the view, a rising `frames`, RAM and the outbox count. The line reads `Postbox <version> | view <view_key>|<label>|<hub_status> | fps <n> | RAM <mb> MB (private <mb> MB) | GPU <mb> MB | outbox <n> | frames <n>`, plus a second line `selected <provider>/<account>/<id>` when a chat is open. Covered by `cargo test -p postbox-ui --features desktop-test renders_shell_with_zero_toolbar_and_window_title`.
- **Check the window opens maximized.** Launch with no `--window-state` on a clean profile and the window covers the monitor. Covered by `cargo test -p postbox-ui --features desktop-test a_remembered_window_opens_maximized_on_the_same_monitor`.
- **Check the relaunch geometry.** After a restart-to-update, the new process receives the remembered geometry on its command line. Covered by `cargo test -p postbox-ui --features desktop-test the_relaunch_carries_the_window_geometry_on_the_command_line` and `cargo test -p postbox-ui --features desktop-test a_remembered_window_opens_maximized_on_the_same_monitor`.
- **Check cadence.** The first check waits for the first frame, then the interval is two minutes, and the focus path respects the cooldown and the cold-start busy state. Covered by `cargo test -p postbox-ui --features desktop-test the_scheduler_checks_after_the_first_frame_and_not_before`, `cargo test -p postbox-ui --features desktop-test focus_checks_respect_cold_start_busy_state_and_the_cooldown` and `cargo test -p postbox-ui --features desktop-test the_check_cadence_matches_the_zig_schedule_and_keeps_cold_start_clear`.
- **Auto check stages and offers the card.** Covered by `cargo test -p postbox-ui --features desktop-test auto_check_stages_the_download_and_offers_the_restart_card`.
- **The pill is persistent, the card is not.** `Esc` leaves both the card and the pill on screen; `Later` hides only the card and keeps the pill; clicking the pill restarts and installs. Covered by `cargo test -p postbox-ui --features desktop-test the_header_pill_survives_escape_and_later_and_restarts_the_update` and `cargo test -p postbox-ui --features desktop-test later_hides_the_card_for_that_version_and_a_newer_one_re_prompts`.
- **A newer release after a dismissal.** Dismiss v0.2.0, then publish v0.3.0: the new tag is fetched and shown. Covered by `cargo test -p postbox-ui --features desktop-test a_newer_release_after_a_dismissed_one_is_fetched_and_shown`.
- **A background check never re-downloads the same staged tag.** The already-staged tag is not fetched twice. Covered by `cargo test -p postbox-ui --features desktop-test a_background_check_never_downloads_the_same_staged_tag_again`.
- **SHA-256 fails closed.** Covered by `cargo test -p postbox-ui --features desktop-test a_bad_sha256_fails_closed_without_showing_the_ready_card`.
- **Atomic relaunch.** Covered by `cargo test -p postbox-ui --features desktop-test restart_to_update_swaps_the_binary_atomically_and_relaunches` and `cargo test -p postbox-ui --features desktop-test a_missing_staged_executable_logs_the_commit_failure`.
- **Quiet offline failure.** Covered by `cargo test -p postbox-ui --features desktop-test an_offline_background_check_fails_quietly`.
- **Manual check paths.** A staged reuse, a failed manual check, a nothing-newer message and a failed relaunch each have a test: `a_manual_check_of_a_staged_update_reuses_the_download`, `a_failed_manual_check_shows_a_visible_error_card`, `a_manual_check_with_nothing_newer_says_so_on_screen`, `a_relaunch_that_fails_shows_a_visible_error_card`.
- **Control channel round trip.** `cargo test -p postbox-ctl` runs the parser, the dry-run path and a live round trip against a test server. `cargo test -p postbox-platform` covers the transport parse and the pipe naming.
- **View keys on the live app.** `target\release\postboxctl.exe view all` and `target\release\postboxctl.exe view slack:T01` succeed, and `target\release\postboxctl.exe view whatsapp` fails with `no such view: whatsapp` and exit 1.
- **End-to-end updater.** `cargo test -p postbox-e2e --test tier3_pairwise_combos` covers verify, swap and clean exit record; `cargo test -p postbox-e2e --test tier4_real_world_workloads` covers the atomic swap, rollback and clean restart; `cargo test -p postbox-e2e --test tier1_feature_coverage` covers the `postboxctl` appearance and telemetry session.
- **Release assets.** On the pushed `headSha`, `gh api repos/valentinyeo/postbox-rs/releases/latest --jq '.assets[] | [.name, .size, .digest] | @tsv'` lists `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`, and after `arm64.yml` completes also `postbox-windows-arm64.zip` and `SHA256SUMS-arm64.txt`.
- **Release checksums.** Two acceptable proofs. The cheap one cross-checks the manifest against the manifest and the release:

  ```sh
  gh release download <TAG> --repo valentinyeo/postbox-rs \
    --pattern SHA256SUMS.txt --pattern update.json --dir "$PROOF_DIR/release"
  cd "$PROOF_DIR/release"
  python3 - <<'PY'
  import json
  su = dict(l.split()[::-1] for l in open("SHA256SUMS.txt") if l.strip())
  up = json.load(open("update.json"))
  assert su["postbox-windows-x64.zip"] == up["sha256"] == up["assets"][0]["digest"].removeprefix("sha256:")
  PY
  ```

  The full check needs the payload in the same directory, because `sha256sum -c` verifies every file the manifest lists:

  ```sh
  gh release download <TAG> --repo valentinyeo/postbox-rs \
    --pattern postbox-windows-x64.zip --pattern postbox-setup-x64.exe \
    --pattern SHA256SUMS.txt --pattern update.json --dir "$PROOF_DIR/release"
  cd "$PROOF_DIR/release" && sha256sum -c SHA256SUMS.txt
  ```

- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`, with `release-windows` running only after both test jobs pass.

## Gotchas

- `restart-to-update` replaces `postbox.exe` on disk and relaunches. Only a native Windows run proves it; the GPUI test proves the state machine with a fake relauncher.
- The ready card and the header pill are two different handles. `update-ready-card` disappears on `Later` for that version; `header-update-pill` labelled `Update <tag>` stays on screen after both `Esc` and `Later`, and is the control that restarts. A run that reports "the pill is gone" after `Esc` is reading the card.
- The manifest is `update.json` from the release. A `sha256` in it that disagrees with `SHA256SUMS.txt` fails the check by design, so compare both files, not one.
- `sha256sum -c SHA256SUMS.txt` fails with `FAILED open or read` for both entries when only the two manifest files were downloaded. Download `postbox-windows-x64.zip` and `postbox-setup-x64.exe` into the same directory first, or use the manifest-and-digest cross-check instead.
- A launch with `--no-os-integration` has no control server at all. `postboxctl` then cannot reach the app, and the failure is the flag, not the channel.
- `postboxctl view` takes `"all"` or `<provider>:<account_id>` (`all`, `whatsapp:personal`, `slack:T01`). Bare `inbox` or `whatsapp` returns `no such view: ...` and exit 1, whatever the CLI usage text says.
- Postbox has no `--data-dir` flag. `--db` moves only `postbox.db` with its `-wal` and `-shm`, `--keymap` moves only `keymap.json`, and only `$env:LOCALAPPDATA` (Windows) or `XDG_DATA_HOME` (Unix) moves `hub-media`, `updater.log`, `exit-records.jsonl` and the Unix control socket.
- Staged update files `postbox.exe.staged`, `postbox.exe.staged.exe` and `postbox.exe.old` land beside `postbox.exe` in `install_dir`, so no environment variable moves them. Clean them by exact name in the build output you launched from.
- The focus check has a cooldown, so a rapid focus cycle after a check does nothing. Wait out the cooldown instead of retrying.
- `release-windows` keeps its own `if:` for pushes to `main` and `v*` tags and declares `needs: [core-linux, desktop-windows]`. A release published without both jobs green means the workflow at that tag predates the gate.
- `arm64.yml` triggers on a completed `ci` run for a `main` push, not on a pushed `v*` tag. A tag pushed directly has no ARM64 assets, and a release right after `ci` goes green can be missing them for a minute; check the arm64 run before calling it broken.
- `postboxctl --dry-run` prints the request line and sends nothing. It proves the parser, never the app.
