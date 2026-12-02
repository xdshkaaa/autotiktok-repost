# Guide for coding agents

AutoTikTok Repost is a Rust Telegram bot that schedules TikTok messages and checks delivery and streaks through the signed-in web UI. Review [README.md](README.md), [REQUIREMENTS.md](REQUIREMENTS.md) and [SECURITY.md](SECURITY.md) before changing deployment or browser behavior.

## Where to work

| File | Responsibility |
| --- | --- |
| `src/main.rs` | CLI, Telegram commands, Axum routes, scheduler and job orchestration. |
| `src/model.rs` | State types, link validation and delivery records. |
| `src/store.rs` | Encryption, local state lock and Cloud Storage generation checks. |
| `src/browser.rs` | ChromeDriver session lifecycle, selectors, exact recipient matching and delivery checks. |
| `src/auth.rs` | VPS cookie import and one-use codes. |
| `src/verification.rs` | Owner-driven verification sessions and WebSocket forwarding. |

## Invariants

- Keep Telegram commands and callbacks restricted to the configured owner in a private chat. Keep endpoint secrets distinct and keep the VPS admin endpoints behind SSH forwarding.
- Treat bot tokens, endpoint secrets, encryption keys, cookies, browser profiles, state files, private messages and account identifiers as private. Use synthetic values and DOM fixtures in tests, logs, screenshots and issues.
- Verify the exact TikTok handle before a send. Preserve the one-attempt-per-recipient-per-day record when submission is uncertain. Count a delivery as confirmed only after checking outgoing history.
- Preserve the distinction between TikTok's observed streak and the bot's confirmed sending history. Report an unavailable reading when the page cannot verify it.
- Test browser changes against synthetic fixtures first. Use `probe` to check selectors without submitting a message. Live checks that send messages require the operator's authorization and a consenting test recipient. Leave CAPTCHA and sign-in to the owner.
- Preserve readability of existing encrypted state and selector files when changing stored types or configuration. Update the requirements and deployment steps when behavior changes.

## Checks

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
docker build --platform linux/amd64 -t autotiktok-repost:test .
```

For browser changes, run the existing ignored fixture test with a matching Chrome or Chromium and ChromeDriver pair:

```sh
cargo test --locked chromium_reads_the_recipient_streak_and_outgoing_video -- --ignored
```
