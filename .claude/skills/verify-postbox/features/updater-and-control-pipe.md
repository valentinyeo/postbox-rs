# Updater and control pipe

Postbox checks GitHub Releases for a newer version once after the first frame and then every two minutes, and again when the window regains focus after a cooldown. A newer release is downloaded, its SHA-256 is checked against the manifest, and a persistent `Update v0.1.xxx` pill appears in the header that `Esc` cannot dismiss. Clicking restart swaps the binary atomically, relaunches with the previous window geometry, and a bad hash fails closed with no ready card. The same process serves `postboxctl` over a per-user named pipe on Windows, or a Unix socket elsewhere.

## Sub-features

- **UP-1 Release check** runs once after the first frame, every two minutes after that, and again on focus once the cooldown has passed.
- **UP-2 SHA-256 verification** fails closed: a hash mismatch logs the failure and shows no ready card.
- **UP-3 Persistent update pill** survives `Esc`, offers `Later` for that version, and re-prompts when a strictly newer release appears.
- **UP-4 Atomic relaunch** swaps the staged executable in, relaunches, restores the window geometry and leaves a clean exit record.
- **UP-5 Offline quiet failure** swallows a background check that cannot reach GitHub and shows nothing.
- **UP-6 Control channel** serves `postboxctl` on `\\.\pipe\postbox-control-<user>` on Windows or `<data dir>/control-<user>.sock` elsewhere.
- **UP-7 Release artifacts** publish `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`, plus the ARM64 pair.

## How to get to it (user POV)

- Launch the app and leave the window in front. The first check runs after the first frame.
- Bring the window to the front after a while to trigger a focus check.
- Watch the header for the `Update v0.1.xxx` pill, then click restart, or click `Later`.
- Run `postboxctl.exe status` in a terminal while the app is running.
- Open the GitHub Release for the pushed tag to see the published assets.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: a Windows host or a GitHub-hosted runner, app launched without `--no-os-integration` so the control channel exists, and `postboxctl.exe status` answering. For the release paths, a published tag and its assets.

- **Confirm the app is live.** `target\release\postboxctl.exe status` reports the running `version`, the `view`, a rising `frames`, RAM and `outbox`. Covered by `cargo test -p postbox-ui --features desktop-test renders_shell_with_zero_toolbar_and_window_title`.
- **Check cadence.** The first check waits for the first frame, then the interval is two minutes, and the focus path respects the cooldown and the cold-start busy state. Covered by `cargo test -p postbox-ui --features desktop-test the_scheduler_checks_after_the_first_frame_and_not_before`, `cargo test -p postbox-ui --features desktop-test focus_checks_respect_cold_start_busy_state_and_the_cooldown` and `cargo test -p postbox-ui --features desktop-test the_check_cadence_matches_the_zig_schedule_and_keeps_cold_start_clear`.
- **Auto check stages and offers the card.** Covered by `cargo test -p postbox-ui --features desktop-test auto_check_stages_the_download_and_offers_the_restart_card`.
- **The pill is persistent.** `Esc` cannot dismiss it, and `Later` hides it for that version only. Covered by `cargo test -p postbox-ui --features desktop-test the_header_pill_survives_escape_and_later_and_restarts_the_update` and `cargo test -p postbox-ui --features desktop-test later_hides_the_card_for_that_version_and_a_newer_one_re_prompts`.
- **SHA-256 fails closed.** Covered by `cargo test -p postbox-ui --features desktop-test a_bad_sha256_fails_closed_without_showing_the_ready_card`.
- **Atomic relaunch.** Covered by `cargo test -p postbox-ui --features desktop-test restart_to_update_swaps_the_binary_atomically_and_relaunches` and `cargo test -p postbox-ui --features desktop-test a_missing_staged_executable_logs_the_commit_failure`.
- **Quiet offline failure.** Covered by `cargo test -p postbox-ui --features desktop-test an_offline_background_check_fails_quietly`.
- **Manual check paths.** A staged reuse, a failed manual check, a nothing-newer message and a failed relaunch each have a test: `a_manual_check_of_a_staged_update_reuses_the_download`, `a_failed_manual_check_shows_a_visible_error_card`, `a_manual_check_with_nothing_newer_says_so_on_screen`, `a_relaunch_that_fails_shows_a_visible_error_card`.
- **Control channel round trip.** `cargo test -p postbox-ctl` runs the parser, the dry-run path and a live round trip against a test server. `cargo test -p postbox-platform` covers the transport parse and the pipe naming.
- **End-to-end updater.** `cargo test -p postbox-e2e --test tier3_pairwise_combos` covers verify, swap and clean exit record; `cargo test -p postbox-e2e --test tier4_real_world_workloads` covers the atomic swap, rollback and clean restart; `cargo test -p postbox-e2e --test tier1_feature_coverage` covers the `postboxctl` appearance and telemetry session.
- **Release assets.** On the pushed `headSha`, `gh release view <TAG> --repo valentinyeo/postbox-rs --json assets` lists `postbox-windows-x64.zip`, `postbox-setup-x64.exe`, `SHA256SUMS.txt` and `update.json`, and after `arm64.yml` completes also `postbox-windows-arm64.zip` and `SHA256SUMS-arm64.txt`. Then `sha256sum -c SHA256SUMS.txt` in the download directory exits 0.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`, with `release-windows` running only after both test jobs pass.

## Gotchas

- `restart-to-update` replaces `postbox.exe` on disk and relaunches. Only a native Windows run proves it; the GPUI test proves the state machine with a fake relauncher.
- The manifest is `update.json` from the release. A `sha256` in it that disagrees with `SHA256SUMS.txt` fails the check by design, so compare both files, not one.
- A launch with `--no-os-integration` has no control server at all. `postboxctl` then cannot reach the app, and the failure is the flag, not the channel.
- The focus check has a cooldown, so a rapid focus cycle after a check does nothing. Wait out the cooldown instead of retrying.
- `release-windows` keeps its own `if:` for pushes to `main` and `v*` tags and now also declares `needs: [core-linux, desktop-windows]`. A release published without both jobs green means the workflow at that tag predates the gate.
- The ARM64 assets are added by a separate `arm64.yml` run that triggers on the completed `ci` run. A release right after `ci` goes green can be missing them for a minute; check the `arm64` run before calling it broken.
- `postboxctl --dry-run` prints the request line and sends nothing. It proves the parser, never the app.
