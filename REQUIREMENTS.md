# Host and configuration requirements

## Choose a host

| Requirement | VPS with Docker | Google Cloud Run |
| --- | --- | --- |
| Compute | Start with a Linux x86-64 VPS, 2 vCPUs, 2 GiB RAM and 10 GiB of free disk for the Docker build, runtime image and browser data. These are starting estimates. | The deployment example uses 1 vCPU, 2 GiB RAM and a 540-second request timeout. The included Dockerfile installs the browser and driver. |
| Scheduling | Keep one container running per bot token. The app polls Telegram and schedules work internally. | Cloud Scheduler sends an authenticated POST to `/tick` every minute. |
| Persistent storage | Mount a private host directory at `/data`. The process runs as UID 10001, which needs write access to this directory. | Use a private Cloud Storage bucket and give the Cloud Run service account access to its objects. Enable Cloud Build, Artifact Registry, Secret Manager and Cloud Scheduler in a project with billing. |
| Network | Allow outbound HTTPS to Telegram and TikTok. Use SSH for the loopback admin port. The optional verification viewer needs a separate HTTPS origin, a certificate and a WebSocket-capable reverse proxy. | Allow outbound HTTPS to TikTok, Telegram and Cloud Storage. The Telegram webhook needs access to the Cloud Run HTTPS endpoint. |

Use the [VPS setup](README.md#deploy-to-a-vps-with-docker) or the [Cloud Run setup](README.md#deploy-on-google-cloud) for commands. On a VPS you'll also need SSH access and permissions to run Docker and prepare the mounted directory. Docker includes the Chromium runtime. For native development, interactive `probe` and cookie `capture`, install Rust and Cargo 1.93 or later, a matching Chrome or Chromium and ChromeDriver pair, and access to a graphical desktop for interactive sign-in. Native VPS deployments need a Unix host.

## Accounts and browser configuration

- Create a Telegram bot, get its token and determine the numeric user ID of its owner. Start a private chat with the bot from that account.
- Use a TikTok account that can access TikTok Messages in a browser and has existing conversations with the selected contacts.
- Create a private selector configuration from [selectors.example.json](selectors.example.json). Verify it against the signed-in web UI before scheduling delivery. The included selectors are placeholders. [Selector setup and probe](README.md#verify-your-tiktok-web-ui)

## Environment variables

| Variable | Value |
| --- | --- |
| `BOT_TOKEN` | Telegram bot token from BotFather. |
| `TELEGRAM_OWNER_ID` | Positive numeric Telegram user ID. |
| `STATE_KEY` | Base64-encoded 32-byte encryption key. Back it up separately from the state. |
| `ADMIN_SECRET`, `WEBHOOK_SECRET`, `SCHEDULER_SECRET` | Three distinct secrets of 24–256 ASCII letters, digits, underscores or hyphens. All three are required in both deployment modes. |
| `STATE_FILE` or `STATE_BUCKET` | An absolute local state path enables VPS mode. Without it, the app uses the configured Cloud Storage bucket. |
| `TIKTOK_SELECTORS_FILE` or `TIKTOK_SELECTORS` | Path to the selector JSON file, or the JSON itself as an environment variable. The file takes precedence when both are set. |
| `BOT_TIMEZONE` | IANA time zone for `/time` and delivery dates. Defaults to `Etc/UTC`. Set the intended time zone before reusing a deployment with an existing schedule. |
| `PORT` | App HTTP port. Defaults to `8080`. Keep `8080` for the supplied VPS port mapping and SSH instructions. |
| `VPS_CONTAINER` | Set to `1` for the supplied VPS container. Publish its ports on host loopback. |
| `AUTH_SSH_TARGET` | Operator's SSH destination in `user@host` form for the VPS cookie import instructions. |
| `VERIFICATION_ORIGIN`, `TIKTOK_PROFILE` | Optional VPS settings. Provide an HTTPS origin for manual verification on port `8081`. Set an absolute persistent profile path to enable direct browser sign-in. |
| `CHROME_BIN`, `CHROMEDRIVER`, `NOVNC_ASSETS` | Optional runtime path overrides. The image provides its own Chromium, ChromeDriver and noVNC assets. |

Use [.env.example](.env.example) as a template for a private Docker environment file. Set environment variables through your deployment configuration. The binary reads them from its environment. Keep real credentials, session cookies, profiles and state files outside the checkout. [Security and secret handling](SECURITY.md)
