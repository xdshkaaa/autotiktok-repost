# AutoTikTok Repost

A self-hosted Telegram bot that shares one TikTok video per day with each selected contact and reports the streak visible in each TikTok conversation. The bot, scheduler handler and browser controller are written in Rust. Cloud Run starts the service on request and can scale to zero between requests.

**Status:** The browser flow requires selectors from your logged-in TikTok web UI. The included selector file shows the required structure with placeholder values. Support for reading streaks and verifying shared videos in the live web UI must be checked with your own account before enabling delivery.

Start with the [host and configuration requirements](REQUIREMENTS.md), then choose [Docker on a VPS](#deploy-to-a-vps-with-docker) or [Google Cloud Run](#deploy-on-google-cloud). Coding agents should read [AGENTS.md](AGENTS.md).

## What it does

- Accepts several TikTok contacts via an inline Telegram keyboard.
- Uses the same video for all selected contacts on a given day. It chooses from your saved links when available, or from the visible video links on the TikTok web feed.
- With the Messages selectors configured, scheduled deliveries send the video URL and date as text. The bot reopens the recipient’s conversation to check for that outgoing message. Older selector configurations without a text composer use the native share dialog. A per-recipient daily record prevents automatic duplicate attempts after an uncertain send.
- Reports the observed TikTok streak and the bot's consecutive confirmed sending days. A failed or unsupported web reading is displayed as unavailable. TikTok documents streaks as an exchange of messages, so a delivery by itself does not establish that the streak continued. [TikTok streaks](https://support.tiktok.com/en/using-tiktok/messaging-and-notifications/streaks)
- Stores state in an encrypted local file on a VPS or in a private Cloud Storage bucket on Cloud Run. VPS deployments can also use a persistent Chromium profile for interactive sign-in.

## Telegram commands

| Command | Action |
| --- | --- |
| `/auth` | On a VPS, issue a one-time code to import your TikTok cookies through an SSH-forwarded form. |
| `/add @handle` | Add a contact. Existing conversations must be visible in TikTok Messages. |
| `/people` | Toggle any combination of contacts for delivery and streak checks. |
| `/remove @handle` | Hide a contact and stop sending to it. Its delivery history is retained. |
| `/video <URL>` | Save a full `https://www.tiktok.com/@author/video/123` URL. |
| `/unvideo <URL>`, `/videos` | Remove a link or show the first 20 saved links. |
| `/time HH:MM` | Set a shared daily delivery time in the configured time zone. |
| `/test [@handle]` | Send one test text with a unique marker to an existing chat. The handle can be omitted when exactly one contact is selected. The bot reports success only if the message is visible in the history of a fresh browser session. |
| `/testvideo [@handle] [URL]` | Send the URL as plain text in Messages. If the same link is already visible in the recipient’s outgoing history, the bot reports it and skips sending. Omit the URL to choose a video from the feed. |
| `/check` | Request a fresh streak reading for selected chats on the next scheduler tick. |
| `/status` | Show the most recent reading, its time, and sending history for selected chats. |
| `/pause` | Stop scheduling new sends. Streak checks remain available. A send already in progress can finish. |

## Verify your TikTok web UI

Install Rust 1.93 or later and matching versions of Chrome or Chromium and ChromeDriver. ChromeDriver must be on your path or set in `CHROMEDRIVER`. Optionally set `CHROME_BIN` to the browser executable.

Copy [selectors.example.json](selectors.example.json) to `selectors.json` and replace the example values with CSS selectors for your TikTok web UI. Use Chrome DevTools to inspect a signed-in chat and the share dialog. Prefer stable semantic attributes or data attributes over generated CSS classes.

| Selector | What it must match |
| --- | --- |
| `signed_in` | One visible element on the authenticated Messages screen. |
| `chat_row`, `chat_header` | Conversation rows and the active conversation header. Both require a link to the exact profile or a trusted username field. |
| `handle_field` | Optional selector, relative to a row or header with no profile link. Match the field TikTok uses for the actual `@handle`. A display name is not a trusted handle. |
| `streak_badge`, `no_streak` | Relative to the active chat header. Match the badge containing a single day count. Set the optional `no_streak` only if TikTok actually exposes an explicit absence marker. |
| `share_button`, `share_dialog` | The button that opens native sharing on a video and the dialog it opens. |
| `share_search` | Optional recipient search input inside the dialog. |
| `recipient_row`, `recipient_selected` | Rows inside the dialog that expose the exact handle and the set of checked recipient rows or chips. Exactly one checked recipient must expose the target handle. |
| `send_button` | One send button inside the share dialog. |
| `profile_lookup` | Optional selectors for the verified handle and Message button on a profile. Useful when the chat list shows display names only. The opened chat still has to expose the same exact handle. |
| `text_input`, `text_send_button`, `outgoing_text` | Message composer, optional send button, and outgoing message body for text and video links. When the send button is omitted, the bot presses Enter. |
| `outgoing_message`, `message_id_attribute` | The verified conversation's visible outgoing message rows and a stable, unique per-message `id` or `data-*` attribute. A shared card must expose an anchor to the full video URL. |

Probe one chat and optionally test selecting a recipient in the share dialog before deployment. The probe opens a browser and waits for you to sign in. It stops before sending.

```sh
TIKTOK_SELECTORS_FILE=selectors.json cargo run --locked -- probe @friend \
  'https://www.tiktok.com/@author/video/123'
```

If TikTok exposes only display names or the streak is mobile-only for your account, those browser features cannot be verified by this bot. If forwarded cards have no usable link or stable message ID, the bot can report an attempt as unconfirmed even when the video was delivered.

## Deploy on Google Cloud

Create a Telegram bot with [BotFather](https://core.telegram.org/bots/features#botfather), open its private chat, and identify your numeric Telegram user ID from a Bot API update. Set up a Google Cloud project with billing and the [Google Cloud CLI](https://cloud.google.com/sdk/docs/install). Use an available Cloud Scheduler location for `REGION`. The app and build use the included Dockerfile.

```sh
PROJECT_ID=your-project-id
REGION=europe-west1
STATE_BUCKET=your-globally-unique-private-bucket
SERVICE=autotiktok-repost
TELEGRAM_OWNER_ID=12345678
RUN_ACCOUNT="autotiktok-run@${PROJECT_ID}.iam.gserviceaccount.com"

gcloud config set project "$PROJECT_ID"
gcloud services enable run.googleapis.com cloudbuild.googleapis.com \
  artifactregistry.googleapis.com secretmanager.googleapis.com \
  cloudscheduler.googleapis.com storage.googleapis.com
gcloud iam service-accounts create autotiktok-run
gcloud storage buckets create "gs://$STATE_BUCKET" \
  --location="$REGION" --uniform-bucket-level-access --public-access-prevention
gcloud storage buckets add-iam-policy-binding "gs://$STATE_BUCKET" \
  --member="serviceAccount:$RUN_ACCOUNT" --role=roles/storage.objectUser
```

Create the Secret Manager entries. Supply the Telegram token through your shell or a password manager and keep temporary secret files out of the checkout. The encryption key must decode to 32 bytes. Keep a backup of it.

```sh
umask 077
read -rs BOT_TOKEN
WEBHOOK_SECRET=$(openssl rand -hex 32)
SCHEDULER_SECRET=$(openssl rand -hex 32)
ADMIN_SECRET=$(openssl rand -hex 32)
STATE_KEY=$(openssl rand -base64 32)

printf '%s' "$BOT_TOKEN" | gcloud secrets create autotiktok-bot --data-file=-
printf '%s' "$WEBHOOK_SECRET" | gcloud secrets create autotiktok-webhook --data-file=-
printf '%s' "$SCHEDULER_SECRET" | gcloud secrets create autotiktok-scheduler --data-file=-
printf '%s' "$ADMIN_SECRET" | gcloud secrets create autotiktok-admin --data-file=-
printf '%s' "$STATE_KEY" | gcloud secrets create autotiktok-key --data-file=-
gcloud secrets create autotiktok-selectors --data-file=selectors.json

for secret in bot webhook scheduler admin key selectors; do
  gcloud secrets add-iam-policy-binding "autotiktok-$secret" \
    --member="serviceAccount:$RUN_ACCOUNT" --role=roles/secretmanager.secretAccessor
done
```

Deploy the service. Cloud Run accepts public ingress for the Telegram webhook. The app authenticates each sensitive endpoint with a separate token and restricts Telegram actions to the configured private user.

```sh
gcloud run deploy "$SERVICE" --source=. --region="$REGION" \
  --service-account="$RUN_ACCOUNT" --allow-unauthenticated \
  --min-instances=0 --max-instances=2 --memory=2Gi --cpu=1 --timeout=540s \
  --set-env-vars="STATE_BUCKET=$STATE_BUCKET,TELEGRAM_OWNER_ID=$TELEGRAM_OWNER_ID,BOT_TIMEZONE=Etc/UTC" \
  --set-secrets=BOT_TOKEN=autotiktok-bot:1,WEBHOOK_SECRET=autotiktok-webhook:1,SCHEDULER_SECRET=autotiktok-scheduler:1,ADMIN_SECRET=autotiktok-admin:1,STATE_KEY=autotiktok-key:1,TIKTOK_SELECTORS=autotiktok-selectors:1

SERVICE_URL=$(gcloud run services describe "$SERVICE" --region="$REGION" --format='value(status.url)')

curl --silent --show-error --fail-with-body --config - <<CONFIG
url = "https://api.telegram.org/bot${BOT_TOKEN}/setWebhook"
data-urlencode = "url=${SERVICE_URL}/telegram"
data-urlencode = "secret_token=${WEBHOOK_SECRET}"
data-urlencode = "allowed_updates=[\"message\",\"callback_query\"]"
CONFIG

gcloud scheduler jobs create http autotiktok-tick --location="$REGION" \
  --schedule='* * * * *' --time-zone=Etc/UTC --uri="$SERVICE_URL/tick" \
  --http-method=POST --attempt-deadline=540s \
  --headers="X-AutoTikTok-Scheduler-Token=$SCHEDULER_SECRET"
```

[Deploy from source](https://cloud.google.com/run/docs/deploying-source-code) · [Cloud Scheduler HTTP jobs](https://cloud.google.com/sdk/gcloud/reference/scheduler/jobs/create/http) · [Cloud Storage generation preconditions](https://cloud.google.com/storage/docs/request-preconditions)

### Link TikTok and run a smoke check

```sh
ADMIN_SECRET="$ADMIN_SECRET" cargo run --locked -- capture "$SERVICE_URL"
```

Sign in in the browser that opens, go to Messages and press Enter in the terminal. The Rust client sends only TikTok cookies to the HTTPS service and does not create a cookie export file. Importing while a job is active returns HTTP 409. Repeat after the current job ends.

Send `/add @friend`, enable the contact in `/people`, and use `/check` before setting a delivery time. A successful read produces a Telegram report. Then schedule one consenting test contact, add a known video with `/video`, and confirm both the resulting message and streak in TikTok. You can later enable more contacts. A scheduler tick up to 15 minutes after the scheduled local time can still start that day's job.

If TikTok expires the session or requires interactive verification, the bot reports that Messages could not be opened. Repeat the interactive capture after resolving it. To remove the stored cookies, send an authenticated `DELETE` to `/admin/session` with the `X-AutoTikTok-Admin-Token` header and separately revoke the web session in TikTok.

## Deploy to a VPS with Docker

Build the image with `docker build -t autotiktok-repost .`. Set `STATE_FILE=/data/state.bin` to enable VPS mode. The bot uses Telegram long polling and its own scheduler. Use a single running instance per bot token and remove any existing Telegram webhook before enabling polling.

Clone the repository and prepare the deployment directory on the VPS:

```sh
git clone https://github.com/xdshkaaa/autotiktok-repost.git
cd autotiktok-repost
docker build -t autotiktok-repost .

sudo install -d -m 0755 /opt/autotiktok
sudo install -d -m 0700 -o 10001 /opt/autotiktok/state
sudo install -m 0600 .env.example /opt/autotiktok/bot.env
sudo install -m 0644 selectors.example.json /opt/autotiktok/selectors.json
```

Fill in the environment file and replace the example selectors before starting. Generate an independent value with `openssl rand -hex 32` for each of the three endpoint secrets and use `openssl rand -base64 32` for `STATE_KEY`. Set `AUTH_SSH_TARGET` and `BOT_TIMEZONE` for your deployment. Run Docker with the privileges needed to read the private environment file.

```sh
sudo docker run -d --name autotiktok-repost --restart unless-stopped --init \
  --cap-drop=ALL --security-opt=no-new-privileges --read-only \
  --tmpfs /tmp:rw,nosuid,nodev,size=256m --env HOME=/tmp \
  --env-file /opt/autotiktok/bot.env \
  --mount type=bind,src=/opt/autotiktok/state,dst=/data \
  --mount type=bind,src=/opt/autotiktok/selectors.json,dst=/etc/autotiktok/selectors.json,readonly \
  -p 127.0.0.1:18780:8080 autotiktok-repost
```

Run `curl --fail http://127.0.0.1:18780/health` on the VPS, then `sudo docker exec autotiktok-repost autotiktok-repost doctor` to verify that Chromium and ChromeDriver start. The health endpoint checks HTTP availability. The bot's startup logs show when Telegram long polling connects.

Set `AUTH_SSH_TARGET` to the SSH destination for your VPS, for example `user@your-vps`. Send `/auth` in the owner's private Telegram chat and follow its SSH tunnel instructions. On the forwarded local `/auth` page, paste the one-time code and TikTok cookie JSON, or a `name=value; name=value` Cookie header. The code expires after ten minutes and successful import consumes it. Afterward, use `/check` to verify the TikTok web UI and selectors.

The CLI browser capture also works on the same tunnel:

```sh
ssh -N -L 127.0.0.1:18780:127.0.0.1:18780 user@your-vps
# In another terminal, with ADMIN_SECRET already set securely:
cargo run --locked -- capture http://127.0.0.1:18780
```

### Manual TikTok verification on a VPS

Set `VERIFICATION_ORIGIN` to an HTTPS origin such as `https://verify.example.com`. Add `-p 127.0.0.1:18781:8081` to the Docker run command and configure the HTTPS proxy for that hostname to forward WebSockets and HTTP to `127.0.0.1:18781`. The admin and cookie import endpoints continue to use port `8080`. The container includes Xvfb, x11vnc and noVNC.

Set `TIKTOK_PROFILE=/data/chromium` to replace cookie import with direct login via noVNC. Store the profile on a private persistent mount. Send `/auth`, follow the one-time link, and sign in on TikTok's own page. The bot opens Messages and checks that login survives restarting Chromium. Existing delivery automation is paused when this mode is first enabled and each time a fresh login is requested. Set a new time with `/time` after login if you want to resume it.

When `/test` encounters a TikTok CAPTCHA, the owner receives a link valid for ten minutes and one browser connection. It shows the original isolated Chromium window for manual input. Passing the verification closes access, saves the session, and allows the pending test to resume. After expiration or a lost connection, start a fresh test once the previous attempt finishes.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
docker build --platform linux/amd64 -t autotiktok-repost .
```

The implementation uses the web UI, whose controls, availability and applicable platform rules may change. The project is unaffiliated with TikTok or Telegram. See [SECURITY.md](SECURITY.md) for reporting and secret handling.

MIT licensed. See [LICENSE](LICENSE).
