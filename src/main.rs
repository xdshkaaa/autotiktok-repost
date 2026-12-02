mod auth;
mod browser;
mod model;
mod store;
mod verification;

use std::{env, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{DefaultBodyLimit, State as AppState},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
};
use browser::{Browser, Selectors};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use model::{
    Delivery, MAX_PEOPLE, MAX_VIDEOS, Observation, State, Streak, TestRequest, username, video_url,
};
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use store::Store;
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, time::timeout};

const SESSION_UNAVAILABLE: &str = "TikTok не открыл личные сообщения. Проверь вход через /auth.";
const LEASE_SECONDS: i64 = 10 * 60;
const JOB_TIMEOUT: Duration = Duration::from_secs(8 * 60);
const HELP: &str = "/auth — подключить TikTok\n/add @user — добавить чат\n/remove @user — убрать из рассылки\n/people — выбрать чаты\n/video <URL> — добавить ролик\n/videos — показать список\n/unvideo <URL> — удалить ролик\n/time HH:MM — ежедневное время\n/pause — отключить автоотправку\n/test [@username] — отправить тестовый текст\n/testvideo [@username] [ссылка] — отправить ссылку на ролик\n/check — проверить огоньки в следующий запуск\n/status — последний отчёт";

struct App {
    http: Client,
    store: Store,
    bot: String,
    owner: i64,
    webhook: String,
    admin: String,
    scheduler: String,
    zone: Tz,
    ui: Selectors,
    auth_ssh: Option<String>,
    test_ready: tokio::sync::Notify,
    verification: Option<verification::Verification>,
    profile: Option<std::path::PathBuf>,
}

fn required(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("set {name}"))
}

fn selectors() -> Result<Selectors> {
    let source = if let Some(path) = env::var_os("TIKTOK_SELECTORS_FILE") {
        std::fs::read_to_string(path).context("could not read TIKTOK_SELECTORS_FILE")?
    } else {
        required("TIKTOK_SELECTORS")?
    };
    Selectors::parse(&source)
}

fn secret(name: &str) -> Result<String> {
    let value = required(name)?;
    ensure!(
        (24..=256).contains(&value.len())
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "{name} must be 24–256 ASCII letters, digits, underscores or hyphens"
    );
    Ok(value)
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let http = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let args: Vec<_> = env::args().skip(1).collect();
    if let [command, handle, url] = args.as_slice()
        && command == "queue-video-link"
    {
        let handle = username(handle).context("invalid TikTok username")?;
        let url = video_url(url).context("invalid TikTok video URL")?;
        let store = Store::local(
            http,
            required("STATE_FILE")?.into(),
            &required("STATE_KEY")?,
        )?;
        let queued = store
            .update(|state| {
                if !state.profile_ready {
                    return (Err(anyhow::anyhow!("TikTok profile requires login")), false);
                }
                let now = Utc::now().timestamp();
                if state
                    .test_requested
                    .as_ref()
                    .is_some_and(|job| job.expires_at > now)
                {
                    return (Err(anyhow::anyhow!("another request is queued")), false);
                }
                let reply = queue_test_with_video(
                    state,
                    &handle,
                    now,
                    Some(model::VideoTest::Exact(url.clone())),
                );
                let accepted = state
                    .test_requested
                    .as_ref()
                    .is_some_and(|job| job.expires_at > now);
                if accepted {
                    (Ok(reply.text), true)
                } else {
                    (Err(anyhow::anyhow!(reply.text)), false)
                }
            })
            .await??;
        println!("{queued}");
        return Ok(());
    }
    if let [command, handle, url] = args.as_slice()
        && matches!(command.as_str(), "send-video-link" | "check-video-link")
    {
        let handle = username(handle).context("invalid TikTok username")?;
        let url = video_url(url).context("invalid TikTok video URL")?;
        let profile = std::path::PathBuf::from(required("TIKTOK_PROFILE")?);
        let ui = selectors()?;
        let browser = Browser::start_with_profile(true, Some(&profile)).await?;
        if command == "check-video-link" {
            let result = timeout(
                Duration::from_secs(90),
                browser.test_message_in_history(&ui, &handle, &url),
            )
            .await;
            browser.close().await;
            println!(
                "{}",
                if result?.map_err(|error| anyhow::anyhow!("{error:#}"))? {
                    "Video link found in reopened chat"
                } else {
                    "No matching link in visible outgoing messages"
                }
            );
            return Ok(());
        }
        let sent = timeout(
            Duration::from_secs(90),
            browser.test_message(&ui, &handle, Some(&url)),
        )
        .await;
        browser.close().await;
        match sent? {
            browser::TextOutcome::AlreadyPresent => {
                println!("Video link already present in outgoing chat history")
            }
            browser::TextOutcome::Submitted(message) => {
                let browser = Browser::start_with_profile(true, Some(&profile)).await?;
                let verified = timeout(
                    Duration::from_secs(60),
                    browser.test_message_in_history(&ui, &handle, &message),
                )
                .await
                .is_ok_and(|result| result.unwrap_or(false));
                browser.close().await;
                println!(
                    "{}",
                    if verified {
                        "Video link found in reopened chat"
                    } else {
                        "Clicked Send; video link not confirmed in history"
                    }
                );
            }
            browser::TextOutcome::VerificationRequired => {
                println!("TikTok requires manual CAPTCHA; no send attempted")
            }
            browser::TextOutcome::SessionUnavailable => {
                println!("TikTok Messages session unavailable; no send attempted")
            }
            browser::TextOutcome::ChatUnavailable => {
                println!("Recipient could not be verified; no send attempted")
            }
            browser::TextOutcome::ComposerUnavailable => {
                println!("Message composer unavailable; no send attempted")
            }
            _ => println!("Video link delivery not confirmed"),
        }
        return Ok(());
    }
    if let [command, handle] = args.as_slice()
        && command == "diagnose-chat"
    {
        use std::io::Read;
        let handle = username(handle).context("invalid TikTok username")?;
        let mut input = String::new();
        std::io::stdin()
            .take(128 * 1024)
            .read_to_string(&mut input)?;
        let cookies = auth::parse_cookies(&input).context("invalid TikTok cookie export")?;
        let ui = selectors()?;
        let browser = Browser::start(true).await?;
        let result = async {
            browser
                .restore(&cookies)
                .await
                .context("restore TikTok cookies")?;
            browser.diagnose_chat(&ui, &handle).await
        }
        .await;
        browser.close().await;
        result?;
        println!("Chat identity and text composer verified. No message submitted.");
        return Ok(());
    }
    if args == ["doctor"] {
        let profile = env::var_os("TIKTOK_PROFILE").map(std::path::PathBuf::from);
        let browser = Browser::start_with_profile(true, profile.as_deref()).await?;
        browser.close().await;
        println!("Chromium and ChromeDriver are ready.");
        return Ok(());
    }
    if let [command, url] = args.as_slice()
        && command == "capture"
    {
        return browser::capture(&http, url, &secret("ADMIN_SECRET")?).await;
    }
    if let [command, handle, tail @ ..] = args.as_slice()
        && command == "probe"
        && tail.len() <= 1
    {
        let handle = username(handle).context("invalid TikTok username")?;
        let video = tail
            .first()
            .map(|url| video_url(url).context("use a full TikTok video URL"))
            .transpose()?;
        return browser::probe(&selectors()?, &handle, video.as_deref()).await;
    }
    ensure!(
        args.is_empty(),
        "usage: autotiktok-repost [doctor | queue-video-link @HANDLE VIDEO_URL | check-video-link @HANDLE VIDEO_URL | send-video-link @HANDLE VIDEO_URL | diagnose-chat @HANDLE | capture SERVICE_URL | probe @HANDLE [VIDEO_URL]]"
    );
    let bot = required("BOT_TOKEN")?;
    ensure!(
        bot.split_once(':').is_some_and(|(id, key)| !id.is_empty()
            && id.bytes().all(|c| c.is_ascii_digit())
            && !key.is_empty()
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))),
        "invalid BOT_TOKEN format"
    );
    let local_state = env::var_os("STATE_FILE");
    let store = match local_state.as_ref() {
        Some(path) => Store::local(http.clone(), path.into(), &required("STATE_KEY")?)?,
        None => Store::cloud(
            http.clone(),
            required("STATE_BUCKET")?,
            &required("STATE_KEY")?,
        )?,
    };
    let profile = env::var_os("TIKTOK_PROFILE").map(std::path::PathBuf::from);
    if let Some(path) = &profile {
        ensure!(
            local_state.is_some()
                && env::var_os("VERIFICATION_ORIGIN").is_some()
                && path.is_absolute(),
            "TIKTOK_PROFILE needs VPS mode, an absolute profile directory and VERIFICATION_ORIGIN"
        );
        let mut directory = std::fs::DirBuilder::new();
        use std::os::unix::fs::DirBuilderExt;
        directory.recursive(true).mode(0o700).create(path)?;
        ensure!(
            std::fs::symlink_metadata(path)?.is_dir(),
            "profile must be a directory"
        );
        store
            .update(|state| {
                if state.profile_initialized {
                    // Local storage holds an exclusive process lock. Any prior browser lease
                    // belonged to a process that has already exited.
                    let had_lease = state.lease_until != 0;
                    if state.lease_until > Utc::now().timestamp() && !state.profile_ready {
                        state.login_requested = true;
                    }
                    state.lease_until = 0;
                    return ((), had_lease);
                }
                state.profile_initialized = true;
                state.profile_ready = false;
                state.cookies.clear();
                state.auth = None;
                state.schedule = None;
                state.test_requested = None;
                state.check_requested = false;
                state.lease_until = 0;
                ((), true)
            })
            .await?;
    }
    let app = Arc::new(App {
        store,
        http,
        bot,
        owner: required("TELEGRAM_OWNER_ID")?
            .parse()
            .context("invalid TELEGRAM_OWNER_ID")?,
        webhook: secret("WEBHOOK_SECRET")?,
        admin: secret("ADMIN_SECRET")?,
        scheduler: secret("SCHEDULER_SECRET")?,
        zone: env::var("BOT_TIMEZONE")
            .unwrap_or_else(|_| "Etc/UTC".into())
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid BOT_TIMEZONE"))?,
        ui: selectors()?,
        auth_ssh: local_state
            .as_ref()
            .map(|_| env::var("AUTH_SSH_TARGET").unwrap_or_else(|_| "user@vps".into())),
        test_ready: tokio::sync::Notify::new(),
        profile,
        verification: if local_state.is_some() {
            env::var("VERIFICATION_ORIGIN")
                .ok()
                .map(verification::Verification::new)
                .transpose()?
        } else {
            None
        },
    });
    ensure!(app.owner > 0, "TELEGRAM_OWNER_ID must be positive");
    ensure!(
        app.admin != app.scheduler && app.admin != app.webhook && app.scheduler != app.webhook,
        "endpoint secrets must be distinct"
    );
    let router = Router::new().route("/health", get(|| async { "ok" }));
    let router = if app.profile.is_some() {
        router
    } else {
        router.route("/admin/session", put(import_session).delete(revoke_session))
    };
    let local = local_state.is_some();
    let router = if local && app.profile.is_none() {
        auth::routes(router)
    } else if local {
        router
    } else {
        router
            .route("/telegram", post(telegram))
            .route("/tick", post(tick))
    }
    .layer(DefaultBodyLimit::max(128 * 1024))
    .with_state(Arc::clone(&app));
    let port: u16 = env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .context("invalid PORT")?;
    let bind = if local && env::var_os("VPS_CONTAINER").is_none() {
        "127.0.0.1"
    } else {
        "0.0.0.0"
    };
    let listener = TcpListener::bind((bind, port)).await?;
    if local {
        eprintln!("VPS mode started");
        if app.verification.is_some() {
            let assets = env::var("NOVNC_ASSETS").unwrap_or_else(|_| "/usr/share/novnc".into());
            ensure!(
                std::path::Path::new(&assets).join("core/rfb.js").is_file(),
                "noVNC assets missing"
            );
            let viewer = TcpListener::bind((bind, 8081)).await?;
            let viewer_routes = verification::Verification::routes(Arc::clone(&app), &assets);
            tokio::spawn(async move {
                if axum::serve(viewer, viewer_routes).await.is_err() {
                    eprintln!("verification listener failed");
                }
            });
        }
        tokio::spawn(poll_telegram(Arc::clone(&app)));
        tokio::spawn(local_scheduler(app));
    }
    axum::serve(listener, router).await?;
    Ok(())
}

fn authorized(headers: &HeaderMap, header: &str, prefix: &str, expected: &str) -> bool {
    headers
        .get(header)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix(prefix))
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(expected.as_bytes())))
}

fn internal(operation: &str) -> StatusCode {
    // HTTP errors can carry credentials or private URLs. Log only the operation name.
    eprintln!("{operation} failed");
    StatusCode::SERVICE_UNAVAILABLE
}

async fn import_session(
    AppState(app): AppState<Arc<App>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    if !authorized(&headers, "x-autotiktok-admin-token", "", &app.admin) {
        return StatusCode::UNAUTHORIZED;
    }
    let Some(cookies) = std::str::from_utf8(&body)
        .ok()
        .and_then(auth::parse_cookies)
    else {
        return StatusCode::BAD_REQUEST;
    };
    match app
        .store
        .update(|state| {
            if state.lease_until > Utc::now().timestamp() {
                return (StatusCode::CONFLICT, false);
            }
            state.cookies.clone_from(&cookies);
            state.warned_day = None;
            state.auth = None;
            (StatusCode::NO_CONTENT, true)
        })
        .await
    {
        Ok(StatusCode::NO_CONTENT) => {
            auth::confirm_import(&app);
            StatusCode::NO_CONTENT
        }
        Ok(status) => status,
        Err(_) => internal("session import"),
    }
}

async fn revoke_session(AppState(app): AppState<Arc<App>>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, "x-autotiktok-admin-token", "", &app.admin) {
        return StatusCode::UNAUTHORIZED;
    }
    match app
        .store
        .update(|state| {
            if state.lease_until > Utc::now().timestamp() {
                return (StatusCode::CONFLICT, false);
            }
            state.cookies.clear();
            state.auth = None;
            (StatusCode::NO_CONTENT, true)
        })
        .await
    {
        Ok(status) => status,
        Err(_) => internal("session deletion"),
    }
}

impl App {
    async fn telegram(&self, method: &str, payload: Value) -> Result<()> {
        let response = self
            .http
            .post(format!("https://api.telegram.org/bot{}/{method}", self.bot))
            .json(&payload)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Telegram transport failed"))?;
        ensure!(
            response.status().is_success(),
            "Telegram API HTTP {}",
            response.status()
        );
        let reply: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid Telegram response"))?;
        ensure!(reply["ok"] == true, "Telegram rejected {method}");
        Ok(())
    }

    async fn notify(&self, text: &str, keyboard: Option<Value>) -> Result<()> {
        let mut payload =
            json!({"chat_id":self.owner,"text":text,"link_preview_options":{"is_disabled":true}});
        if let Some(keyboard) = keyboard {
            payload["reply_markup"] = keyboard;
        }
        self.telegram("sendMessage", payload).await
    }
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
    callback_query: Option<Callback>,
}

#[derive(Deserialize)]
struct Message {
    message_id: i64,
    chat: Chat,
    from: Option<User>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct User {
    id: i64,
}

#[derive(Deserialize)]
struct Callback {
    id: String,
    from: User,
    message: Option<Message>,
    data: Option<String>,
}

fn private_owner(message: &Message, owner: i64) -> bool {
    message.chat.kind == "private" && message.chat.id == owner
}

fn keyboard(state: &State) -> Value {
    let mut rows = Vec::new();
    for (name, person) in state.people.iter().filter(|(_, person)| !person.archived) {
        let selected = if person.selected { "✅" } else { "⬜" };
        let next = if person.selected { "off" } else { "on" };
        rows.push(vec![
            json!({"text":format!("{selected} @{name}"),"callback_data":format!("{next}:{name}")}),
        ]);
    }
    json!({"inline_keyboard":rows})
}

fn session_available(app: &App, state: &State) -> bool {
    if app.profile.is_some() {
        state.profile_ready
    } else {
        !state.cookies.is_empty()
    }
}

async fn start_tiktok(app: &App, cookies: &[Value]) -> Result<Browser> {
    let browser = Browser::start_with_profile(true, app.profile.as_deref()).await?;
    if app.profile.is_none()
        && let Err(error) = browser.restore(cookies).await
    {
        browser.close().await;
        return Err(error);
    }
    Ok(browser)
}

fn response(state: &State, app: &App, now: DateTime<Utc>) -> String {
    let date = now.with_timezone(&app.zone).date_naive();
    let time = state
        .schedule
        .map_or_else(|| "пауза".into(), |time| time.format("%H:%M").to_string());
    let mut text = format!(
        "Расписание {time} ({}) · роликов {}",
        app.zone,
        state.videos.len()
    );
    if !session_available(app, state) {
        text.push_str("\nTikTok: требуется вход.");
    }
    if state.check_requested {
        text.push_str("\nПроверка огоньков в очереди.");
    }
    if let Some(test) = &state.test_requested {
        text.push_str(&format!(
            "\nТестовое сообщение для @{} в очереди.",
            test.handle
        ));
    }
    if !state.people.values().any(|person| person.selected) {
        text.push_str("\nПолучатели не выбраны. Открой /people.");
    }
    for (name, person) in state.people.iter().filter(|(_, person)| person.selected) {
        let streak = person.streak.as_ref().map_or_else(
            || "🔥 ещё не проверен".into(),
            |obs| match obs.streak {
                Streak::Days(days) => format!("🔥 {days}"),
                Streak::Absent => "огонёк отсутствует".into(),
                Streak::Unavailable => "🔥 не удалось прочитать".into(),
            },
        );
        let checked = person
            .streak
            .as_ref()
            .and_then(|obs| DateTime::from_timestamp(obs.timestamp, 0))
            .map_or_else(String::new, |time| {
                format!(" · {}", time.with_timezone(&app.zone).format("%d.%m %H:%M"))
            });
        let delivery = match person.attempts.get(&date) {
            Some(Delivery::Sent) => "отправлено",
            Some(Delivery::PreflightFailed) => "не удалось открыть чат или выбрать получателя",
            Some(Delivery::Unconfirmed) => "попытка без подтверждения",
            None => "попытки ещё нет",
        };
        text.push_str(&format!(
            "\n@{name} · {streak}{checked} · бот {} дн. подряд · сегодня: {delivery}",
            person.bot_days(date)
        ));
    }
    text
}

struct Reply {
    text: String,
    markup: Option<Value>,
}

impl Reply {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            markup: None,
        }
    }
}

fn action(state: &mut State, app: &App, text: &str) -> Reply {
    let (command, input) = text
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((text.trim(), ""));
    let input = input.trim();
    match command.split('@').next().unwrap_or_default() {
        "/start" | "/help" => Reply::text(HELP),
        "/auth" => {
            if app.profile.is_some() {
                if state.login_requested || state.lease_until > Utc::now().timestamp() {
                    return Reply::text("Браузер занят. Дождись завершения текущей операции.");
                }
                state.profile_ready = false;
                state.login_requested = true;
                state.schedule = None;
                state.check_requested = false;
                state.test_requested = None;
                return Reply::text(
                    "Открываю браузер для ручного входа в TikTok. Следующим сообщением пришлю ссылку.",
                );
            }
            let Some(target) = &app.auth_ssh else {
                return Reply::text("Для входа в TikTok запусти команду capture из README.");
            };
            let (code, grant) = auth::Grant::issue();
            state.auth = Some(grant);
            Reply::text(format!(
                "Код для подключения TikTok: {code}\nДействует 10 минут и используется один раз.\n\nНа компьютере открой SSH-туннель:\nssh -N -L 127.0.0.1:18780:127.0.0.1:18780 {target}\n\nЗатем открой http://127.0.0.1:18780/auth и вставь код и куки в форму."
            ))
        }
        "/add" => {
            let Some(name) = username(input) else {
                return Reply::text("Формат /add @username");
            };
            if !state
                .people
                .get(&name)
                .is_some_and(|person| !person.archived)
                && state
                    .people
                    .values()
                    .filter(|person| !person.archived)
                    .count()
                    >= MAX_PEOPLE
            {
                return Reply::text(format!(
                    "Лимит {MAX_PEOPLE} контактов. Удали один командой /remove."
                ));
            }
            state.people.entry(name.clone()).or_default().archived = false;
            Reply::text(format!("@{name} в списке. Включи отправку через /people."))
        }
        "/remove" => {
            let Some(name) = username(input) else {
                return Reply::text("Формат /remove @username");
            };
            // Keep the daily attempt if the contact is removed and added back later.
            if let Some(person) = state.people.get_mut(&name) {
                person.selected = false;
                person.archived = true;
            }
            Reply::text(format!("@{name} убран из рассылки."))
        }
        "/people" => {
            if state.people.values().all(|person| person.archived) {
                Reply::text("Добавь получателей через /add @username.")
            } else {
                Reply {
                    text: "Выбери получателей. Галочка включает отправку и проверку.".into(),
                    markup: Some(keyboard(state)),
                }
            }
        }
        "/video" | "/unvideo" => {
            let Some(url) = video_url(input) else {
                return Reply::text(
                    "Нужна полная ссылка вида https://www.tiktok.com/@author/video/123",
                );
            };
            if command.starts_with("/unvideo") {
                state.videos.remove(&url);
                Reply::text("Ролик убран из списка.")
            } else if state.videos.len() >= MAX_VIDEOS {
                Reply::text(format!("В списке уже {MAX_VIDEOS} роликов."))
            } else {
                state.videos.insert(url);
                Reply::text(format!("Роликов в списке: {}.", state.videos.len()))
            }
        }
        "/videos" => {
            let text = state
                .videos
                .iter()
                .take(20)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                Reply::text("Список пуст. Добавь ролик через /video.")
            } else {
                Reply::text(format!(
                    "Первые {} из {}\n{text}",
                    state.videos.len().min(20),
                    state.videos.len()
                ))
            }
        }
        "/time" => {
            if app.profile.is_some() && !session_available(app, state) {
                return Reply::text("Сначала войди в TikTok через /auth.");
            }

            let Ok(time) = NaiveTime::parse_from_str(input, "%H:%M") else {
                return Reply::text("Формат /time 21:00");
            };
            state.schedule = Some(time);
            Reply::text(format!(
                "Отправка ежедневно в {} ({}).",
                time.format("%H:%M"),
                app.zone
            ))
        }
        "/pause" => {
            state.schedule = None;
            Reply::text("Автоотправка на паузе. /check доступна.")
        }
        "/testvideo" => {
            if !session_available(app, state) {
                return Reply::text("Сначала подключи сессию TikTok через /auth.");
            }
            let (handle, video) = if input.is_empty()
                || input.starts_with('@') && !input.contains(char::is_whitespace)
            {
                (input, model::VideoTest::FromFeed)
            } else {
                let (handle, link) = input
                    .split_once(char::is_whitespace)
                    .map_or(("", input), |(handle, link)| (handle, link.trim()));
                let Some(video) = video_url(link) else {
                    return Reply::text("Формат /testvideo [@username] [ссылка на ролик TikTok].");
                };
                (handle, model::VideoTest::Exact(video))
            };
            queue_test_with_video(state, handle, Utc::now().timestamp(), Some(video))
        }
        "/test" => {
            if !session_available(app, state) {
                return Reply::text("Сначала подключи сессию TikTok через /auth.");
            }
            queue_test(state, input, Utc::now().timestamp())
        }
        "/check" => {
            if !session_available(app, state) {
                Reply::text("Сначала подключи сессию TikTok.")
            } else if !state.people.values().any(|person| person.selected) {
                Reply::text("Сначала выбери получателей через /people.")
            } else {
                state.check_requested = true;
                Reply::text("Проверю огоньки при следующем запуске.")
            }
        }
        "/status" => Reply::text(response(state, app, Utc::now())),
        _ => Reply::text("Доступные команды — /help."),
    }
}

fn queue_test(state: &mut State, input: &str, now: i64) -> Reply {
    queue_test_with_video(state, input, now, None)
}

fn queue_test_with_video(
    state: &mut State,
    input: &str,
    now: i64,
    video: Option<model::VideoTest>,
) -> Reply {
    if state.lease_until > now {
        return Reply::text("Браузер занят. Дождись результата текущего запуска.");
    }
    if state
        .test_requested
        .as_ref()
        .is_some_and(|job| job.expires_at > now)
    {
        return Reply::text("Тест уже в очереди. Дождись результата.");
    }
    let handle = if input.is_empty() {
        let mut selected = state
            .people
            .iter()
            .filter(|(_, person)| person.selected && !person.archived);
        match (selected.next(), selected.next()) {
            (Some((handle, _)), None) => Some(handle.clone()),
            (None, _) => {
                return Reply::text(
                    "Выбери получателя через /people или укажи /test @username из списка.",
                );
            }
            _ => return Reply::text("Выбрано несколько чатов. Укажи один: /test @username."),
        }
    } else {
        username(input).filter(|handle| {
            state
                .people
                .get(handle)
                .is_some_and(|person| !person.archived)
        })
    };
    let Some(handle) = handle else {
        return Reply::text("Формат /test @username. Сначала добавь этот чат через /add.");
    };
    let kind = if video.is_some() {
        "Тест ролика"
    } else {
        "Текстовый тест"
    };
    state.test_requested = Some(TestRequest {
        handle: handle.clone(),
        expires_at: now + 5 * 60,
        video,
    });
    Reply::text(format!("{kind} для @{handle} в очереди. Сообщу результат."))
}

async fn telegram(
    AppState(app): AppState<Arc<App>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    if !authorized(
        &headers,
        "x-telegram-bot-api-secret-token",
        "",
        &app.webhook,
    ) {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(update) = serde_json::from_slice(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let result = handle_update(&app, update).await;
    if result.is_err() {
        internal("Telegram webhook")
    } else {
        StatusCode::OK
    }
}

#[derive(Deserialize)]
struct PollResponse {
    ok: bool,
    result: Vec<Update>,
}

async fn poll_telegram(app: Arc<App>) {
    let mut offset = 0;
    let mut connected = false;
    loop {
        let result = poll_once(&app, &mut offset).await;
        if result.is_ok() {
            if !connected {
                eprintln!("Telegram long polling connected");
                connected = true;
            }
        } else {
            if connected {
                eprintln!("Telegram long polling disconnected");
                connected = false;
            } else {
                eprintln!("Telegram long poll failed");
            }
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
    }
}

async fn poll_once(app: &App, offset: &mut i64) -> Result<()> {
    let response = app
        .http
        .post(format!(
            "https://api.telegram.org/bot{}/getUpdates",
            app.bot
        ))
        .timeout(Duration::from_secs(40))
        .json(
            &json!({"offset":*offset,"timeout":25,"allowed_updates":["message","callback_query"]}),
        )
        .send()
        .await?
        .error_for_status()?
        .json::<PollResponse>()
        .await?;
    ensure!(response.ok, "Telegram rejected long polling");
    for update in response.result {
        let next = update.update_id.saturating_add(1);
        handle_update(app, update).await?;
        *offset = next;
    }
    Ok(())
}

async fn local_scheduler(app: Arc<App>) {
    loop {
        if run_tick(&app).await.is_err() {
            eprintln!("local scheduled job failed");
        }
        let delay = 60 - Utc::now().timestamp().rem_euclid(60);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(delay as u64)) => {}
            _ = app.test_ready.notified() => {}
        }
    }
}

async fn normalize_video_command(app: &App, text: String) -> String {
    let mut parts = text.split_whitespace();
    let Some(command) = parts.next().and_then(|command| command.split('@').next()) else {
        return text;
    };
    if !matches!(command, "/video" | "/unvideo" | "/testvideo") {
        return text;
    }
    let Some(link) = parts.last() else {
        return text;
    };
    let Some(mut url) = model::short_video_url(link) else {
        return text;
    };
    for _ in 0..4 {
        let Ok(response) = app
            .http
            .get(url.clone())
            .timeout(Duration::from_secs(4))
            .send()
            .await
        else {
            break;
        };
        if !response.status().is_redirection() {
            break;
        }
        let Some(next) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| url.join(location).ok())
        else {
            break;
        };
        if let Some(video) = video_url(next.as_str()) {
            let prefix = text.trim_end().strip_suffix(link).unwrap_or_default();
            return format!("{prefix}{video}");
        }
        let Some(short) = model::short_video_url(next.as_str()) else {
            break;
        };
        url = short;
    }
    text
}

async fn handle_update(app: &App, update: Update) -> Result<()> {
    let now = Utc::now().timestamp();
    if let Some(message) = update.message
        && private_owner(&message, app.owner)
        && message.from.is_some_and(|user| user.id == app.owner)
        && let Some(text) = message.text
    {
        let text = normalize_video_command(app, text).await;
        let reply = app
            .store
            .update(|state| {
                if state
                    .last_updates
                    .get(&update.update_id)
                    .is_some_and(|time| now - *time < 2 * 86400)
                {
                    return (None, false);
                }
                let reply = action(state, app, &text);
                state.last_updates.retain(|_, time| now - *time < 2 * 86400);
                state.last_updates.insert(update.update_id, now);
                (Some(reply), true)
            })
            .await?;
        if let Some(reply) = reply {
            let notified = app.notify(&reply.text, reply.markup).await;
            if text
                .split_whitespace()
                .next()
                .and_then(|command| command.split('@').next())
                .is_some_and(|command| matches!(command, "/test" | "/testvideo" | "/auth"))
            {
                app.test_ready.notify_one();
            }
            notified?;
        }
    }
    if let Some(callback) = update.callback_query
        && callback.from.id == app.owner
        && let Some(message) = callback.message
        && private_owner(&message, app.owner)
        && let Some((toggle, name)) = callback
            .data
            .as_deref()
            .and_then(|data| data.split_once(':'))
        && matches!(toggle, "on" | "off")
        && let Some(name) = username(name)
    {
        let markup = app
            .store
            .update(|state| {
                if state
                    .last_updates
                    .get(&update.update_id)
                    .is_some_and(|time| now - *time < 2 * 86400)
                {
                    return (None, false);
                }
                if let Some(person) = state
                    .people
                    .get_mut(&name)
                    .filter(|person| !person.archived)
                {
                    person.selected = toggle == "on";
                }
                state.last_updates.retain(|_, time| now - *time < 2 * 86400);
                state.last_updates.insert(update.update_id, now);
                (Some(keyboard(state)), true)
            })
            .await?;
        if let Some(markup) = markup {
            let _ = app
                .telegram(
                    "editMessageReplyMarkup",
                    json!({
                        "chat_id":app.owner,"message_id":message.message_id,"reply_markup":markup
                    }),
                )
                .await;
        }
        let _ = app
            .telegram(
                "answerCallbackQuery",
                json!({"callback_query_id":callback.id}),
            )
            .await;
    }
    Ok(())
}

struct Job {
    lease: i64,
    day: Option<NaiveDate>,
    people: Vec<String>,
    video: Option<String>,
    cookies: Vec<Value>,
    check: bool,
}

fn due_day(now: DateTime<Utc>, zone: Tz, time: Option<NaiveTime>) -> Option<NaiveDate> {
    let local = now.with_timezone(&zone);
    let time = time?;
    let today = local.date_naive();
    if model::delivery_window(local.time(), time) {
        return Some(today);
    }
    let yesterday = today.pred_opt()?;
    let delay = local
        .naive_local()
        .signed_duration_since(yesterday.and_time(time))
        .num_seconds();
    (0..15 * 60).contains(&delay).then_some(yesterday)
}

fn daily_seed(day: NaiveDate) -> usize {
    (day.num_days_from_ce() as usize).wrapping_mul(2_654_435_761)
}

async fn tick(AppState(app): AppState<Arc<App>>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, "x-autotiktok-scheduler-token", "", &app.scheduler) {
        return StatusCode::UNAUTHORIZED;
    }
    if run_tick(&app).await.is_err() {
        internal("scheduled job")
    } else {
        StatusCode::NO_CONTENT
    }
}

async fn run_test(app: &App) -> Result<()> {
    let now = Utc::now().timestamp();
    let lease = now + LEASE_SECONDS + if app.verification.is_some() { 960 } else { 0 };
    let pending = app
        .store
        .update(|state| {
            if state.lease_until > now {
                return (None, false);
            }
            let Some(request) = state.test_requested.take() else {
                return (None, false);
            };
            let recipient_exists = state
                .people
                .get(&request.handle)
                .is_some_and(|person| !person.archived);
            if request.expires_at <= now || !recipient_exists || !session_available(app, state) {
                return (Some((request, None)), true);
            }
            state.lease_until = lease;
            (Some((request, Some(state.cookies.clone()))), true)
        })
        .await?;
    let Some((request, cookies)) = pending else {
        return Ok(());
    };
    let handle = request.handle;
    let Some(cookies) = cookies else {
        app.notify(
            &format!(
                "Тест для @{handle} отменён. Проверь сессию и получателя, затем повтори /test."
            ),
            None,
        )
        .await?;
        return Ok(());
    };

    let pick_video = matches!(request.video, Some(model::VideoTest::FromFeed));
    let mut link = match request.video {
        Some(model::VideoTest::Exact(url)) => Some(url),
        _ => None,
    };
    let (result, updated_session) = match start_tiktok(app, &cookies).await {
        Ok(browser) => {
            let mut result = if pick_video {
                link = timeout(Duration::from_secs(30), browser.choose_video(0))
                    .await
                    .ok()
                    .and_then(Result::ok);
                if let Some(url) = &link {
                    timeout(
                        Duration::from_secs(90),
                        browser.test_message(&app.ui, &handle, Some(url)),
                    )
                    .await
                    .unwrap_or(browser::TextOutcome::Unconfirmed)
                } else {
                    browser::TextOutcome::VideoUnavailable
                }
            } else {
                timeout(
                    Duration::from_secs(90),
                    browser.test_message(&app.ui, &handle, link.as_deref()),
                )
                .await
                .unwrap_or(browser::TextOutcome::Unconfirmed)
            };
            let mut manually_verified = false;
            if matches!(result, browser::TextOutcome::VerificationRequired)
                && let Some(verification) = &app.verification
            {
                result = match verification
                    .wait(app, &browser, verification::Purpose::Captcha)
                    .await
                {
                    Ok(verification::WaitOutcome::Completed) => {
                        manually_verified = true;
                        timeout(
                            Duration::from_secs(90),
                            browser.resume_test_message(&app.ui, &handle, link.as_deref()),
                        )
                        .await
                        .unwrap_or(browser::TextOutcome::Unconfirmed)
                    }
                    Ok(verification::WaitOutcome::Expired) => {
                        browser::TextOutcome::VerificationExpired
                    }
                    Ok(verification::WaitOutcome::Disconnected) => {
                        browser::TextOutcome::VerificationDisconnected
                    }
                    Err(error) => {
                        eprintln!("verification viewer: {error}");
                        browser::TextOutcome::VerificationRequired
                    }
                };
            }
            let updated = if app.profile.is_none()
                && (manually_verified
                    || matches!(
                        result,
                        browser::TextOutcome::Submitted(_)
                            | browser::TextOutcome::ComposerUnavailable
                    )) {
                browser
                    .cookies()
                    .await
                    .ok()
                    .filter(|cookies| !cookies.is_empty())
            } else {
                None
            };
            browser.close().await;
            (result, updated)
        }
        Err(_) => (browser::TextOutcome::BrowserUnavailable, None),
    };
    let invalid_profile =
        app.profile.is_some() && matches!(result, browser::TextOutcome::SessionUnavailable);
    let text = match result {
        browser::TextOutcome::AlreadyPresent => {
            format!("Ссылка на этот ролик уже есть среди исходящих в чате @{handle}.")
        }
        browser::TextOutcome::Submitted(message) => {
            let session = updated_session.as_deref().unwrap_or(&cookies);
            if confirm_in_fresh_browser(app, &handle, &message, session).await {
                format!(
                    "✅ Тест для @{handle} отображается в истории чата после повторного открытия."
                )
            } else {
                format!(
                    "Бот нажал отправку для @{handle}. Проверить появление сообщения в истории чата не удалось."
                )
            }
        }
        browser::TextOutcome::Unconfirmed => {
            format!("Не удалось подтвердить отправку @{handle}. Проверь чат перед повтором.")
        }
        browser::TextOutcome::SessionUnavailable => format!(
            "Тест для @{handle} не отправлен. TikTok не открыл личные сообщения с сохранённой сессией. Проверь вход через /auth."
        ),
        browser::TextOutcome::ChatUnavailable => format!(
            "Тест для @{handle} не отправлен. TikTok открылся, но точный получатель не подтверждён."
        ),
        browser::TextOutcome::VerificationRequired => format!(
            "Тест для @{handle} не отправлен. TikTok требует ручного подтверждения CAPTCHA в браузере на VPS."
        ),
        browser::TextOutcome::VerificationDisconnected => {
            format!("Проверка для @{handle} прервана: вкладка отключилась. Браузер освобождён.")
        }
        browser::TextOutcome::VerificationExpired => format!(
            "Тест для @{handle} не отправлен. Время ручной проверки истекло. Запусти /test для новой ссылки."
        ),
        browser::TextOutcome::ComposerUnavailable => format!(
            "Тест для @{handle} не отправлен. Поле сообщения недоступно, содержит черновик или не настроено подтверждение доставки."
        ),
        browser::TextOutcome::VideoUnavailable => {
            "Не удалось выбрать ролик в ленте. Укажи ссылку в /testvideo.".into()
        }
        browser::TextOutcome::BrowserUnavailable => {
            "Тест не отправлен. Не удалось запустить Chromium.".into()
        }
    };
    app.store
        .update(|state| {
            if state.lease_until != lease {
                return ((), false);
            }
            if invalid_profile {
                state.profile_ready = false;
                state.schedule = None;
                state.test_requested = None;
                state.check_requested = false;
            }
            if let Some(cookies) = &updated_session {
                state.cookies.clone_from(cookies);
            }
            state.lease_until = 0;
            ((), true)
        })
        .await?;
    app.notify(&text, None).await?;
    Ok(())
}

async fn confirm_in_fresh_browser(
    app: &App,
    handle: &str,
    message: &str,
    cookies: &[Value],
) -> bool {
    let Ok(browser) = start_tiktok(app, cookies).await else {
        return false;
    };
    let confirmed = timeout(Duration::from_secs(60), async {
        browser
            .test_message_in_history(&app.ui, handle, message)
            .await
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false));
    browser.close().await;
    confirmed
}

async fn run_profile_login(app: &App) -> Result<bool> {
    let (Some(path), Some(verification)) = (&app.profile, &app.verification) else {
        return Ok(false);
    };
    let now = Utc::now().timestamp();
    let lease = now + LEASE_SECONDS + 120;
    let claimed = app
        .store
        .update(|state| {
            if !state.login_requested || state.lease_until > now {
                return (false, false);
            }
            state.login_requested = false;
            state.lease_until = lease;
            (true, true)
        })
        .await?;
    if !claimed {
        return Ok(false);
    }

    let result = async {
        let browser = Browser::start_with_profile(true, Some(path))
            .await
            .context("start Chromium with saved profile")?;
        let result = async {
            if browser.signed_in(&app.ui).await.is_ok()
                && browser.login_completed(&app.ui).await.unwrap_or(false)
            {
                return Ok(verification::WaitOutcome::Completed);
            }
            browser
                .start_login()
                .await
                .context("open the TikTok sign-in page")?;
            verification
                .wait(app, &browser, verification::Purpose::Login)
                .await
        }
        .await;
        browser.close().await;
        result
    }
    .await;
    let result = if matches!(result, Ok(verification::WaitOutcome::Completed)) {
        async {
            let browser = start_tiktok(app, &[]).await?;
            let saved = async {
                browser.signed_in(&app.ui).await?;
                browser.login_completed(&app.ui).await
            }
            .await;
            browser.close().await;
            ensure!(saved?, "login did not survive Chromium restart");
            Ok(verification::WaitOutcome::Completed)
        }
        .await
    } else {
        result
    };
    let ready = matches!(result, Ok(verification::WaitOutcome::Completed));
    app.store
        .update(|state| {
            if state.lease_until != lease {
                return ((), false);
            }
            state.profile_ready = ready;
            state.lease_until = 0;
            ((), true)
        })
        .await?;
    let text = match result {
        Ok(verification::WaitOutcome::Completed) => {
            "✅ Вход в TikTok подтверждён. Профиль сохранён на VPS. Автоотправка на паузе."
        }
        Ok(verification::WaitOutcome::Expired) => {
            "Вход в TikTok не подтверждён за 10 минут. Запусти /auth для новой ссылки."
        }
        Ok(verification::WaitOutcome::Disconnected) => {
            "Окно входа отключилось. Браузер освобождён. Для новой ссылки используй /auth."
        }
        Err(error) => {
            eprintln!("manual TikTok login failed: {error:#}");
            "Профиль TikTok не удалось подтвердить. Проверь доступ к аккаунту в приложении перед повторным /auth."
        }
    };
    app.notify(text, None).await?;
    Ok(true)
}

async fn run_tick(app: &App) -> Result<()> {
    if run_profile_login(app).await? {
        return Ok(());
    }
    run_test(app).await?;
    let now = Utc::now();
    let lease = now.timestamp() + LEASE_SECONDS;
    let job = app
        .store
        .update(|state| {
            if state.lease_until > now.timestamp()
                || (app.profile.is_some() && !state.profile_ready)
            {
                return (None, false);
            }
            let day =
                due_day(now, app.zone, state.schedule).filter(|day| Some(*day) != state.warned_day);
            let check = state.check_requested;
            let people: Vec<_> = state
                .people
                .iter()
                .filter(|(_, person)| {
                    person.selected
                        && !person.archived
                        && (check || day.is_some_and(|day| !person.attempts.contains_key(&day)))
                })
                .map(|(name, _)| name.clone())
                .collect();
            if people.is_empty() {
                return (None, false);
            }
            let video = day.and_then(|day| {
                state.day_videos.get(&day).cloned().or_else(|| {
                    let index = daily_seed(day).checked_rem(state.videos.len())?;
                    state.videos.iter().nth(index).cloned()
                })
            });
            if !check && day.is_none() {
                return (None, false);
            }
            state.lease_until = lease;
            state.check_requested = false;
            (
                Some(Job {
                    lease,
                    day,
                    people,
                    video,
                    cookies: state.cookies.clone(),
                    check,
                }),
                true,
            )
        })
        .await?;
    let Some(job) = job else { return Ok(()) };
    let result = if app.profile.is_none() && job.cookies.is_empty() {
        Err("Нужен вход в TikTok. Подключи сессию заново.")
    } else {
        run_browser(app, &job).await
    };

    let summary = app
        .store
        .update(|state| {
            if state.lease_until != job.lease {
                return (None, false);
            }
            if app.profile.is_some() && result == Err(SESSION_UNAVAILABLE) {
                state.profile_ready = false;
                state.schedule = None;
                state.test_requested = None;
            }
            // Keep a failed login from sending the same notification on every scheduler tick.
            if result.is_err() && job.day.is_some() {
                state.warned_day = job.day;
            }
            state.lease_until = 0;
            (Some(response(state, app, Utc::now())), true)
        })
        .await?;
    if let Some(summary) = summary {
        let text = match result {
            Ok(()) => summary,
            Err(error) => format!("{error}\n\n{summary}"),
        };
        app.notify(&text, None).await?;
    }
    Ok(())
}

async fn run_browser(app: &App, job: &Job) -> std::result::Result<(), &'static str> {
    let browser = start_tiktok(app, &job.cookies)
        .await
        .map_err(|_| "Не удалось запустить Chromium или открыть сессию TikTok.")?;
    let result = timeout(JOB_TIMEOUT, job_in_browser(app, job, &browser)).await;
    browser.close().await;
    result.unwrap_or(Err("Запуск превысил лимит времени. Проверь /status."))
}

async fn job_in_browser(
    app: &App,
    job: &Job,
    browser: &Browser,
) -> std::result::Result<(), &'static str> {
    let signed_in = browser.signed_in(&app.ui).await;
    let state_changed = "Состояние изменилось во время запуска. Проверь /status.";
    let storage_error = "Не удалось сохранить состояние бота.";
    if let Err(error) = signed_in {
        if error.is::<browser::VerificationRequired>() {
            return Err("TikTok требует ручного подтверждения CAPTCHA в браузере на VPS.");
        }
        return Err(SESSION_UNAVAILABLE);
    }
    let mut discovery_failed = false;
    let video = if let Some(day) = job.day {
        let selected = match &job.video {
            Some(video) => Some(video.clone()),
            None => browser.choose_video(daily_seed(day)).await.ok(),
        };
        if let Some(video) = selected {
            Some(
                app.store
                    .update(|state| {
                        if state.lease_until != job.lease {
                            return (None, false);
                        }
                        let chosen = state
                            .day_videos
                            .entry(day)
                            .or_insert_with(|| video.clone())
                            .clone();
                        state
                            .day_videos
                            .retain(|date, _| (day - *date).num_days() <= 7);
                        (Some(chosen), true)
                    })
                    .await
                    .map_err(|_| storage_error)?
                    .ok_or(state_changed)?,
            )
        } else {
            discovery_failed = true;
            None
        }
    } else {
        None
    };
    for name in &job.people {
        let mut can_check = job.check || discovery_failed;
        let mut streak = Streak::Unavailable;
        let mut confirmed = false;
        let mut attempted = false;
        if let (Some(day), Some(video)) = (job.day, &video) {
            let needs_attempt = app
                .store
                .update(|state| {
                    let needed = state.schedule.is_some()
                        && state.people.get(name).is_some_and(|person| {
                            person.selected
                                && !person.archived
                                && !person.attempts.contains_key(&day)
                        });
                    (needed, false)
                })
                .await
                .map_err(|_| storage_error)?;
            if needs_attempt {
                let prepared = browser.prepare_delivery(&app.ui, name, video, day).await;
                let delivery = if prepared.is_ok() {
                    Delivery::Unconfirmed
                } else {
                    Delivery::PreflightFailed
                };
                attempted = app
                    .store
                    .update(|state| {
                        let claimed = state.lease_until == job.lease
                            && state.lease_until > Utc::now().timestamp()
                            && state.claim(name, day, delivery);
                        (claimed, claimed)
                    })
                    .await
                    .map_err(|_| storage_error)?;
                if attempted {
                    match prepared {
                        Ok(prepared) => match browser.deliver(&app.ui, prepared, name, video).await
                        {
                            Ok((sent, observed)) => {
                                confirmed = sent;
                                streak = observed;
                            }
                            Err(_) => can_check = true,
                        },
                        Err(_) => can_check = true,
                    }
                }
            }
        }
        if can_check && matches!(streak, Streak::Unavailable) {
            streak = browser
                .streak(&app.ui, name)
                .await
                .unwrap_or(Streak::Unavailable);
        }
        if attempted || can_check {
            let saved = app
                .store
                .update(|state| {
                    if state.lease_until != job.lease {
                        return (false, false);
                    }
                    let Some(person) = state.people.get_mut(name) else {
                        return (true, false);
                    };
                    person.streak = Some(Observation {
                        timestamp: Utc::now().timestamp(),
                        streak,
                    });
                    if let Some(day) = job.day.filter(|_| confirmed && attempted) {
                        person.attempts.insert(day, Delivery::Sent);
                    }
                    (true, true)
                })
                .await
                .map_err(|_| storage_error)?;
            if !saved {
                return Err(state_changed);
            }
        }
        if app.profile.is_none() {
            persist_cookies(app, job, browser)
                .await
                .map_err(|_| storage_error)?;
        }
    }
    if discovery_failed {
        return Err("В веб-ленте не нашлось ссылки на ролик. Добавь один через /video.");
    }
    Ok(())
}

async fn persist_cookies(app: &App, job: &Job, browser: &Browser) -> Result<()> {
    let cookies = browser.cookies().await?;
    let saved = app
        .store
        .update(|state| {
            if state.lease_until != job.lease {
                return (false, false);
            }
            if cookies.is_empty() {
                return (true, false);
            }
            state.cookies.clone_from(&cookies);
            (true, true)
        })
        .await?;
    ensure!(saved, "job lease changed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_video_test_keeps_the_exact_video_and_recipient() {
        let mut state = State::default();
        state.people.insert(
            "friend".into(),
            model::Person {
                selected: true,
                ..Default::default()
            },
        );
        let video = "https://www.tiktok.com/@author/video/123";
        queue_test_with_video(
            &mut state,
            "",
            100,
            Some(model::VideoTest::Exact(video.into())),
        );
        let request = state.test_requested.unwrap();
        assert_eq!(request.handle, "friend");
        assert!(matches!(request.video, Some(model::VideoTest::Exact(url)) if url == video));
    }

    #[test]
    fn late_tick_uses_the_previous_local_calendar_day() {
        let zone = chrono_tz::Asia::Novosibirsk;
        let time = NaiveTime::from_hms_opt(23, 58, 0);
        let edge = DateTime::parse_from_rfc3339("2026-12-01T17:03:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            due_day(edge, zone, time),
            NaiveDate::from_ymd_opt(2026, 12, 1)
        );
        assert_eq!(
            due_day(edge + chrono::Duration::minutes(10), zone, time),
            None
        );
    }

    #[test]
    fn keyboard_carries_independent_selection_and_omits_archived_people() {
        let mut state = State::default();
        state.people.insert(
            "alice".into(),
            model::Person {
                selected: true,
                ..Default::default()
            },
        );
        state.people.insert("ben".into(), model::Person::default());
        state.people.insert(
            "carla".into(),
            model::Person {
                archived: true,
                ..Default::default()
            },
        );
        let result = keyboard(&state);
        assert_eq!(result["inline_keyboard"].as_array().unwrap().len(), 2);
        assert_eq!(
            result["inline_keyboard"][0][0]["callback_data"],
            "off:alice"
        );
        assert_eq!(result["inline_keyboard"][1][0]["callback_data"], "on:ben");
    }
    #[test]
    fn test_command_requires_one_recipient_and_queues_at_most_one_request() {
        let mut state = State {
            cookies: vec![json!({"name":"example"})],
            ..State::default()
        };
        for name in ["alice", "ben"] {
            state.people.insert(
                name.into(),
                model::Person {
                    selected: true,
                    ..Default::default()
                },
            );
        }
        queue_test(&mut state, "", 100);
        assert!(state.test_requested.is_none());
        queue_test(&mut state, "@nope", 100);
        assert!(state.test_requested.is_none());
        queue_test(&mut state, "@alice", 100);
        queue_test(&mut state, "@ben", 101);
        assert_eq!(state.test_requested.as_ref().unwrap().handle, "alice");
        queue_test(&mut state, "@ben", 401);
        assert_eq!(state.test_requested.as_ref().unwrap().handle, "ben");
    }
}
