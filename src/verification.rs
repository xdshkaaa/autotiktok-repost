use std::{process::Stdio, sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, Command},
    sync::watch,
    time::{Instant, sleep, timeout},
};
use tower_http::services::ServeDir;

use crate::browser::LoginProgress;

const WINDOW: Duration = Duration::from_secs(600);
const VNC_PORT: u16 = 5909;
const PROTOCOL: &str = "autotiktok-vnc";

#[derive(Clone, Copy)]
pub enum Purpose {
    Captcha,
    Login,
}

pub enum WaitOutcome {
    Completed,
    Expired,
    Disconnected,
}

struct DisconnectSignal(watch::Sender<bool>);

impl Drop for DisconnectSignal {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

struct Connection {
    deadline: Instant,
    closed: watch::Receiver<bool>,
    disconnected: DisconnectSignal,
}

pub struct Verification {
    origin: String,
    grant: Mutex<Option<Grant>>,
}

struct Grant {
    token: String,
    deadline: Instant,
    disconnect: Option<DisconnectSignal>,
    closed: watch::Sender<bool>,
}

struct RemoteSession<'a> {
    verification: &'a Verification,
    _vnc: Child,
}

impl Drop for RemoteSession<'_> {
    fn drop(&mut self) {
        if let Some(grant) = self.verification.grant.lock().unwrap().take() {
            grant.closed.send_replace(true);
        }
    }
}

impl Verification {
    pub fn new(origin: String) -> Result<Self> {
        let url = reqwest::Url::parse(&origin)?;
        ensure!(
            url.scheme() == "https" && url.origin().ascii_serialization() == origin,
            "VERIFICATION_ORIGIN must be an HTTPS origin without a trailing slash"
        );
        Ok(Self {
            origin,
            grant: Mutex::new(None),
        })
    }

    pub fn routes(app: std::sync::Arc<crate::App>, assets: &str) -> Router {
        Router::new()
            .route("/", get(page))
            .route(
                "/viewer.js",
                get(|| async {
                    (
                        [
                            ("content-type", "text/javascript"),
                            ("cache-control", "no-store"),
                        ],
                        include_str!("verification.js"),
                    )
                }),
            )
            .route("/socket", get(socket))
            .nest_service("/novnc", ServeDir::new(assets))
            .with_state(app)
    }

    pub async fn wait(
        &self,
        app: &crate::App,
        browser: &crate::browser::Browser,
        purpose: Purpose,
    ) -> Result<WaitOutcome> {
        let display = browser.display().context("missing verification display")?;
        let port = VNC_PORT.to_string();
        let mut process = Command::new("x11vnc")
            .args([
                "-display",
                display,
                "-localhost",
                "-no6",
                "-rfbport",
                &port,
                "-nopw",
                "-forever",
                "-noxdamage",
                "-nosel",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/tmp")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        sleep(Duration::from_millis(350)).await;
        ensure!(
            process.try_wait()?.is_none(),
            "x11vnc could not open the browser display"
        );
        let mut bytes = [0; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let deadline = Instant::now() + WINDOW;
        let (closed, _) = watch::channel(false);
        let (disconnect, mut disconnected) = watch::channel(false);
        {
            let mut active = self.grant.lock().unwrap();
            ensure!(
                active.is_none(),
                "a verification session is already pending"
            );
            *active = Some(Grant {
                token: token.clone(),
                deadline,
                disconnect: Some(DisconnectSignal(disconnect)),
                closed,
            });
        }
        let _session = RemoteSession {
            verification: self,
            _vnc: process,
        };
        let (instructions, button) = match purpose {
            Purpose::Captcha => (
                "TikTok просит пройти CAPTCHA. Открой браузер и реши её вручную. Ссылка действует 10 минут.",
                "Пройти проверку TikTok",
            ),
            Purpose::Login => (
                "Открой Chromium и войди на странице TikTok. Бот откроет личные сообщения, подтвердит вход и закроет доступ. Ссылка действует 10 минут.",
                "Войти в TikTok",
            ),
        };
        app.notify(
            instructions,
            Some(serde_json::json!({"inline_keyboard":[[{
                "text":button,"url":format!("{}/#{token}", self.origin)
            }]]})),
        )
        .await?;

        let observe = async {
            let mut clear = 0;
            let mut feed_checks = 0;
            let mut opened_messages = false;
            loop {
                let connected = self
                    .grant
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|grant| grant.disconnect.is_none());
                let cleared = connected && match purpose {
                    Purpose::Captcha => browser.verification_cleared().await,
                    Purpose::Login => match browser.login_progress(&app.ui).await {
                        Ok(LoginProgress::MessagesReady) => Ok(true),
                        Ok(LoginProgress::SignedInOnFeed) if !opened_messages => {
                            feed_checks += 1;
                            if feed_checks == 2 {
                                opened_messages = true;
                                if browser.open_messages_after_login().await.is_err() {
                                    eprintln!(
                                        "manual TikTok login: could not open Messages automatically"
                                    );
                                }
                            }
                            Ok(false)
                        }
                        _ => {
                            feed_checks = 0;
                            Ok(false)
                        }
                    },
                }
                .unwrap_or(false);
                if cleared {
                    clear += 1;
                    if clear == 2 {
                        return WaitOutcome::Completed;
                    }
                } else {
                    clear = 0;
                }
                sleep(Duration::from_secs(2)).await;
            }
        };
        Ok(tokio::select! {
            biased;
            result = observe => result,
            _ = disconnected.changed() => WaitOutcome::Disconnected,
            _ = tokio::time::sleep_until(deadline) => WaitOutcome::Expired,
        })
    }

    fn claim(&self, token: &str) -> Option<Connection> {
        let mut active = self.grant.lock().unwrap();
        let grant = active.as_mut()?;
        if Instant::now() >= grant.deadline
            || !bool::from(grant.token.as_bytes().ct_eq(token.as_bytes()))
        {
            return None;
        }
        Some(Connection {
            deadline: grant.deadline,
            closed: grant.closed.subscribe(),
            disconnected: grant.disconnect.take()?,
        })
    }
}

async fn page() -> impl IntoResponse {
    (
        [
            ("cache-control", "no-store"),
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'",
            ),
            ("referrer-policy", "no-referrer"),
            ("x-content-type-options", "nosniff"),
        ],
        Html(include_str!("verification.html")),
    )
}

async fn socket(
    State(app): State<std::sync::Arc<crate::App>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(verification) = &app.verification else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        != Some(verification.origin.as_str())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some((protocol, token)) = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(','))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if protocol.trim() != PROTOCOL {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(connection) = verification.claim(token.trim()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    upgrade
        .protocols([PROTOCOL])
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| relay(socket, connection))
}

async fn relay(mut socket: WebSocket, connection: Connection) {
    let Connection {
        deadline,
        mut closed,
        disconnected: _disconnected,
    } = connection;
    if *closed.borrow() {
        return;
    }
    let connected = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", VNC_PORT)).await {
                break stream;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    let Ok(stream) = connected else {
        return;
    };
    let (mut reader, mut writer) = stream.into_split();
    let mut buffer = vec![0; 32768];
    let exchange = async {
        loop {
            tokio::select! {
                input = reader.read(&mut buffer) => match input {
                    Ok(0) | Err(_) => break,
                    Ok(n) => if socket.send(Message::Binary(buffer[..n].to_vec().into())).await.is_err() { break; }
                },
                incoming = socket.recv() => match incoming {
                    Some(Ok(Message::Binary(bytes))) => if writer.write_all(&bytes).await.is_err() { break; },
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => break,
                },
            }
        }
    };
    tokio::select! {
        _ = exchange => {}
        _ = tokio::time::sleep_until(deadline) => {}
        _ = closed.changed() => {}
    }
    let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_are_single_use_and_expire() {
        let verification = Verification::new("https://captcha.example.com".into()).unwrap();
        let (closed, _) = watch::channel(false);
        let (disconnect, mut disconnected) = watch::channel(false);
        *verification.grant.lock().unwrap() = Some(Grant {
            token: "secret".into(),
            deadline: Instant::now() + WINDOW,
            disconnect: Some(DisconnectSignal(disconnect)),
            closed,
        });
        assert!(verification.claim("bad").is_none());
        let connection = verification.claim("secret").unwrap();
        assert!(!*disconnected.borrow_and_update());
        assert!(verification.claim("secret").is_none());
        drop(connection);
        assert!(disconnected.has_changed().unwrap_or(true));
        assert!(*disconnected.borrow());
        let mut grant = verification.grant.lock().unwrap();
        let (disconnect, _) = watch::channel(false);
        grant.as_mut().unwrap().disconnect = Some(DisconnectSignal(disconnect));
        grant.as_mut().unwrap().deadline = Instant::now();
        drop(grant);
        assert!(verification.claim("secret").is_none());
    }
}
