# Postbox

Native Windows GPUI desktop messaging client for WhatsApp, Slack, Telegram, Signal, and SMS (Google Messages) via `/v1/wazig/*`.

- Builds and tests run on GitHub Actions (`core-linux`, `desktop-windows`, `release-windows`). Never run `cargo`, `rustc`, `rustfmt`, or `rustup` locally on this VPS.
- Live Hub arrival latency probe: `.claude/skills/verify-postbox/scripts/measure-arrival-latency.py --channels whatsapp,slack`.
