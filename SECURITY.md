# Security policy

## Reporting

Send reports privately using **Security → Report a vulnerability** if the repository has GitHub private vulnerability reporting enabled. Otherwise, contact a maintainer through a published private channel. If none is listed, use a public issue only to ask for a private channel. Include the commit or version, impact, and reproduction steps with synthetic data. Keep credentials, cookies, personal identifiers, and private messages out of reports and attachments.

## Deployment and secrets

- Run one deployment per owner and TikTok account. Use a dedicated Cloud Run service account, a private bucket with public access prevention, and Secret Manager. Give the service account access only to the project resources it uses. Limit who can read or edit the Cloud Scheduler job because it includes the scheduler token.
- Set distinct, randomly generated webhook, scheduler, and session administration secrets. The Telegram webhook verifies Telegram's secret header, then admits commands and button callbacks only from the owner's private chat.
- On a VPS, expose the cookie form only on loopback with SSH forwarding. The owner's `/auth` command issues a one-time code valid for ten minutes. Paste cookies into the forwarded form, outside Telegram.
- The admin endpoint accepts TikTok cookies over HTTPS or an SSH-forwarded loopback URL. The capture command uploads them directly to the configured service. Never post cookies, the Telegram bot token, or admin URLs with credentials in a chat or issue.
- The bot encrypts the state object before upload with XChaCha20-Poly1305 and a fresh random nonce. The key stays outside the bucket. A key change requires migration of the encrypted state or a fresh state object. Access to both the key and state can expose TikTok cookies and contact history.
- The optional verification site exposes only an isolated browser. The one-use access token is delivered to the owner, stays out of the HTTP request URL, and expires after ten minutes. Keep VNC bound to loopback and publish only the dedicated HTTPS viewer port.
- Direct login on a VPS keeps Chromium's profile on the configured persistent filesystem. Treat this directory as a session credential. Restrict its permissions, use trusted storage and avoid backing it up without encryption. Log in only on the TikTok page shown in the viewer. Chromium's password saving is disabled.
- ChromeDriver listens on loopback. Keep it private and use current Chromium and ChromeDriver versions. In Cloud Run, Chromium runs with its inner sandbox disabled inside the Cloud Run container boundary. Run the provided non-root image with a narrowly scoped service account.
- The browser verifies the target handle and requires a single selected recipient. An uncertain final click is recorded and will not be automatically repeated for that recipient and day. A reread of the outgoing message can still fail if TikTok changes its DOM.
- Cookie saving does not extend an expired login. The bot expects the owner to complete login and any account verification interactively.

## If credentials leak

Pause the scheduler and delete the stored cookies through the admin endpoint once an active browser job has finished. Revoke the TikTok web session through TikTok and rotate affected tokens and secrets. Deploy a revision pinned to the new Secret Manager versions and update the Telegram webhook and Scheduler configuration as appropriate. If the encryption key is compromised, assume any copies of the encrypted state are readable and revoke the web session even if the latest object was deleted. Account for bucket soft-delete and version retention when permanently removing data.

The state includes selected and archived handles, dated delivery records, the latest observed streak per contact, and session cookies. Application logs contain operation names and status, without cookies, chat contents, or tokens. Inspect platform logging and retention settings separately.
