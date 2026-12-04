---
name: verify-postbox
description: Verify Postbox Rust changes via GitHub Actions, live Hub arrival-latency probes, Windows release artifact checksums, and Windows postboxctl driving.
---

# Verify Postbox

Follow these steps to prove a shipped Postbox change end to end:

1. Never run `cargo`, `rustc`, `rustfmt`, or `rustup` locally on the shared VPS.
2. Check CI on the commit via REST: `gh api repos/valentinyeo/postbox-rs/commits/<sha>/check-runs` and wait until `core-linux` and `desktop-windows` succeed.
3. For sync, SSE, or Hub messaging changes, run the live private-DM probe:
   `python3 .claude/skills/verify-postbox/scripts/measure-arrival-latency.py --channels whatsapp,slack`
4. After merging to `main`, wait for `release-windows` to publish the release.
5. Check `gh api repos/valentinyeo/postbox-rs/releases/latest` and confirm `target_commitish` equals the merged `main` SHA.
6. Download `SHA256SUMS.txt` and `update.json` from that release tag.
7. Confirm the `postbox-windows-x64.zip` SHA-256 and byte size match across `SHA256SUMS.txt`, `update.json`, and the GitHub asset digest.
8. Confirm `postbox-setup-x64.exe` matches `SHA256SUMS.txt` and the GitHub asset digest.
9. For UI changes on a Windows host, launch Postbox and drive the live window via `postboxctl view` and `postboxctl` subcommands (`select-chat`, `send`, `react`, `archive`, `unarchive`, `pin`, `unpin`).
10. Report Linux headless tests as state-model proof only; GPUI pixel rendering is proven on Windows.
