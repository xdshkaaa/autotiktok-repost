use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Client, Method, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    time::sleep,
};

use crate::model::{Streak, tiktok_url, video_url};

const ELEMENT: &str = "element-6066-11e4-a52e-4f735466cecf";
const MESSAGES: &str = "https://www.tiktok.com/messages";
const COOKIE_FIELDS: &[&str] = &[
    "name",
    "value",
    "domain",
    "path",
    "expires",
    "httpOnly",
    "secure",
    "sameSite",
    "priority",
    "sourceScheme",
    "sourcePort",
    "partitionKey",
];

#[derive(Deserialize)]
pub struct Selectors {
    pub signed_in: String,
    pub chat_row: String,
    pub chat_header: String,
    pub handle_field: Option<String>,
    pub streak_badge: String,
    #[serde(default)]
    pub no_streak: Option<String>,
    pub share_button: String,
    pub share_dialog: String,
    pub recipient_row: String,
    pub recipient_selected: String,
    pub send_button: String,
    pub outgoing_message: String,
    pub message_id_attribute: String,
    #[serde(default)]
    pub share_search: Option<String>,
    #[serde(default)]
    pub text_input: Option<String>,
    #[serde(default)]
    pub text_send_button: Option<String>,
    #[serde(default)]
    pub outgoing_text: Option<String>,
    #[serde(default)]
    pub outgoing_text_direction: Option<String>,
    #[serde(default)]
    pub share_popover: Option<String>,
    #[serde(default)]
    pub profile_lookup: Option<ProfileLookup>,
}

#[derive(Deserialize)]
pub struct ProfileLookup {
    pub handle: String,
    pub message_button: String,
}

impl Selectors {
    pub fn parse(json: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(json).context("invalid TIKTOK_SELECTORS")?;
        ensure!(
            [
                &config.signed_in,
                &config.chat_row,
                &config.chat_header,
                &config.streak_badge,
                &config.share_button,
                &config.share_dialog,
                &config.recipient_row,
                &config.recipient_selected,
                &config.send_button,
                &config.outgoing_message,
            ]
            .iter()
            .all(|selector| !selector.trim().is_empty()),
            "selectors must be non-empty"
        );
        ensure!(
            config.message_id_attribute.starts_with("data-") || config.message_id_attribute == "id",
            "message ID must use an id or data-* attribute"
        );
        Ok(config)
    }
}

#[derive(Debug)]
pub struct VerificationRequired;

impl std::fmt::Display for VerificationRequired {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("TikTok requires manual CAPTCHA verification")
    }
}

impl std::error::Error for VerificationRequired {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoginProgress {
    Pending,
    SignedInOnFeed,
    MessagesReady,
}

fn login_progress(path: &str, has_session: bool, messages_ready: bool) -> LoginProgress {
    if !has_session {
        return LoginProgress::Pending;
    }
    match path.trim_end_matches('/') {
        "/messages" if messages_ready => LoginProgress::MessagesReady,
        "" | "/foryou" | "/following" => LoginProgress::SignedInOnFeed,
        _ => LoginProgress::Pending,
    }
}

#[derive(Debug)]
pub struct ShareRecipientUnverified;

impl std::fmt::Display for ShareRecipientUnverified {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("TikTok's share picker did not expose a verifiable recipient")
    }
}

impl std::error::Error for ShareRecipientUnverified {}

pub enum TextOutcome {
    AlreadyPresent,
    Submitted(String),
    Unconfirmed,
    ChatUnavailable,
    SessionUnavailable,
    VerificationRequired,
    VerificationExpired,
    VerificationDisconnected,
    ComposerUnavailable,
    BrowserUnavailable,
    VideoUnavailable,
}

const TEST_MESSAGE: &str = "Тестовое сообщение от бота.";

fn new_test_message() -> String {
    use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
    format!("{TEST_MESSAGE} [{:016x}]", OsRng.next_u64())
}

pub enum PreparedDelivery {
    Message { input: String, message: String },
    Share(PreparedShare),
}

pub struct PreparedShare {
    dialog: String,
    before: Vec<String>,
}

pub struct Browser {
    http: Client,
    base: String,
    session: String,
    _driver: Child,
    display: Option<(String, Child)>,
    _profile_lock: Option<File>,
}

fn lock_profile(profile: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .read(true)
        .write(true)
        .open(profile.join(".autotiktok-lock"))?;
    lock.try_lock()
        .context("Chromium profile is already in use")?;

    // A container restart removes /tmp while leaving Chrome's profile symlinks on disk.
    let socket_link = profile.join("SingletonSocket");
    let Ok(target) = fs::read_link(&socket_link) else {
        return Ok(lock);
    };
    if target.starts_with("/tmp")
        && target
            .file_name()
            .is_some_and(|name| name == "SingletonSocket")
        && fs::metadata(&socket_link)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && fs::symlink_metadata(profile.join("SingletonLock")).is_ok_and(|entry| entry.is_symlink())
    {
        for name in ["SingletonLock", "SingletonCookie", "SingletonSocket"] {
            let path = profile.join(name);
            if fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_symlink()) {
                fs::remove_file(path).context("could not remove a stale Chromium lock")?;
            }
        }
        eprintln!("Removed stale Chromium profile lock");
    }
    Ok(lock)
}

impl Browser {
    pub async fn start(headless: bool) -> Result<Self> {
        Self::start_with_profile(headless, None).await
    }

    pub async fn start_with_profile(
        headless: bool,
        profile: Option<&std::path::Path>,
    ) -> Result<Self> {
        let profile_lock = profile.map(lock_profile).transpose()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let display = if headless && std::env::var_os("VERIFICATION_ORIGIN").is_some() {
            let mut server = Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-nolisten",
                    "tcp",
                    "-screen",
                    "0",
                    "1200x900x24",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let stdout = server.stdout.take().context("missing display output")?;
            let mut lines = BufReader::new(stdout).lines();
            let number = tokio::time::timeout(Duration::from_secs(8), lines.next_line())
                .await??
                .context("Xvfb did not start")?
                .parse::<u16>()
                .context("invalid display number")?;
            Some((format!(":{number}"), server))
        } else {
            None
        };
        let mut driver =
            Command::new(std::env::var("CHROMEDRIVER").unwrap_or_else(|_| "chromedriver".into()));
        driver.env_clear();
        for key in [
            "PATH",
            "HOME",
            "TMPDIR",
            "LANG",
            "DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "WAYLAND_DISPLAY",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
        ] {
            if let Some(value) = std::env::var_os(key) {
                driver.env(key, value);
            }
        }
        if let Some((name, _)) = &display {
            driver.env("DISPLAY", name);
        }
        let driver = driver
            .arg(format!("--port={port}"))
            .arg("--allowed-ips=127.0.0.1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("could not start ChromeDriver")?;
        let base = format!("http://127.0.0.1:{port}");
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()?;
        let mut ready = false;
        for _ in 0..40 {
            if http
                .get(format!("{base}/status"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        ensure!(ready, "ChromeDriver did not start");
        let mut args = vec![
            "--lang=en-US",
            "--window-size=1440,1000",
            "--disable-dev-shm-usage",
        ];
        if headless {
            args.push("--disable-gpu");
            if display.is_none() {
                args.push("--headless=new");
            }
        }
        if std::env::var_os("K_SERVICE").is_some() || std::env::var_os("VPS_CONTAINER").is_some() {
            args.push("--no-sandbox");
        }
        let profile_argument = profile.map(|path| format!("--user-data-dir={}", path.display()));
        if let Some(argument) = &profile_argument {
            args.extend([
                argument.as_str(),
                "--disk-cache-size=16777216",
                "--media-cache-size=16777216",
                "--disable-session-crashed-bubble",
            ]);
        }
        let mut chrome = json!({"args":args, "prefs":{
            "credentials_enable_service": false,
            "profile.password_manager_enabled": false
        }});
        if let Ok(binary) = std::env::var("CHROME_BIN") {
            chrome["binary"] = json!(binary);
        }
        let response = http
            .post(format!("{base}/session"))
            .json(&json!({"capabilities":{"alwaysMatch":{
                "browserName":"chrome","pageLoadStrategy":"eager","goog:chromeOptions":chrome,
                "timeouts":{"implicit":0,"pageLoad":18000,"script":10000}
            }}}))
            .send()
            .await?;
        ensure!(response.status().is_success(), "could not start Chromium");
        let response: Value = response.json().await?;
        let session = response["value"]["sessionId"]
            .as_str()
            .context("missing WebDriver session")?
            .to_owned();
        Ok(Self {
            http,
            base,
            session,
            _driver: driver,
            display,
            _profile_lock: profile_lock,
        })
    }

    pub fn display(&self) -> Option<&str> {
        self.display.as_ref().map(|(name, _)| name.as_str())
    }

    pub async fn start_login(&self) -> Result<()> {
        self.goto("https://www.tiktok.com/login").await?;
        Ok(())
    }

    pub async fn login_completed(&self, ui: &Selectors) -> Result<bool> {
        Ok(self.login_progress(ui).await? == LoginProgress::MessagesReady)
    }

    pub async fn open_messages_after_login(&self) -> Result<()> {
        self.goto(MESSAGES).await?;
        Ok(())
    }

    pub async fn login_progress(&self, ui: &Selectors) -> Result<LoginProgress> {
        let url = self.current_url().await?;
        let path = url.path().trim_end_matches('/');
        if !matches!(path, "" | "/foryou" | "/following" | "/messages")
            || !self.verification_cleared().await?
        {
            return Ok(LoginProgress::Pending);
        }
        // Avoid leaving an unfinished login dialog on the feed.
        if path != "/messages"
            && !self
                .visible(None, "[role=dialog], [aria-modal=true]")
                .await?
                .is_empty()
        {
            return Ok(LoginProgress::Pending);
        }
        let cookies = self.cookies().await?;
        let has_session = cookies.iter().any(|cookie| {
            matches!(
                cookie["name"].as_str(),
                Some("sessionid" | "sessionid_ss" | "sid_tt")
            ) && cookie["value"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        });
        let messages_ready =
            path == "/messages" && self.visible(None, &ui.signed_in).await?.len() == 1;
        Ok(login_progress(path, has_session, messages_ready))
    }

    pub async fn verification_cleared(&self) -> Result<bool> {
        self.current_url().await?;
        match self.check_for_verification().await {
            Ok(()) => Ok(true),
            Err(error) if error.is::<VerificationRequired>() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub async fn resume_test_message(
        &self,
        ui: &Selectors,
        handle: &str,
        link: Option<&str>,
    ) -> TextOutcome {
        let Ok(url) = self.current_url().await else {
            return TextOutcome::ChatUnavailable;
        };
        let path = url.path().trim_end_matches('/');
        let verified = if path == "/messages" {
            self.person(ui, None, &ui.chat_header, handle).await.is_ok()
                || self.select_chat(ui, handle).await.is_ok()
        } else if path.eq_ignore_ascii_case(&format!("/@{handle}")) {
            self.select_chat(ui, handle).await.is_ok()
        } else {
            false
        };
        if !verified {
            return TextOutcome::ChatUnavailable;
        }
        let (Some(input), Some(_)) = (&ui.text_input, &ui.outgoing_text) else {
            return TextOutcome::ComposerUnavailable;
        };
        self.send_test_text(ui, handle, input, link).await
    }

    async fn command(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(
            method,
            format!("{}/session/{}{}", self.base, self.session, path),
        );
        if let Some(body) = body {
            req = req.json(&body);
        }
        let response = req.send().await?;
        ensure!(
            response.status().is_success(),
            "WebDriver command failed ({})",
            response.status()
        );
        Ok(response.json::<Value>().await?["value"].take())
    }

    pub async fn close(self) {
        let _ = self.command(Method::DELETE, "", None).await;
    }

    async fn cdp(&self, command: &str, params: Value) -> Result<Value> {
        self.command(
            Method::POST,
            "/goog/cdp/execute",
            Some(json!({"cmd":command,"params":params})),
        )
        .await
    }

    pub async fn restore(&self, cookies: &[Value]) -> Result<()> {
        self.cdp("Storage.setCookies", json!({"cookies":cookies}))
            .await?;
        Ok(())
    }

    pub async fn cookies(&self) -> Result<Vec<Value>> {
        let result = self.cdp("Storage.getCookies", json!({})).await?;
        Ok(clean_cookies(
            result["cookies"]
                .as_array()
                .context("missing Chrome cookies")?,
        ))
    }

    pub async fn goto(&self, url: &str) -> Result<Url> {
        ensure!(
            tiktok_url(&Url::parse(url)?),
            "unexpected navigation target"
        );
        self.command(Method::POST, "/url", Some(json!({"url":url})))
            .await?;
        self.current_url().await
    }

    async fn current_url(&self) -> Result<Url> {
        let current = self.command(Method::GET, "/url", None).await?;
        let current = Url::parse(current.as_str().context("missing browser URL")?)?;
        ensure!(
            tiktok_url(&current),
            "TikTok redirected outside its web origin"
        );
        Ok(current)
    }

    async fn elements(&self, parent: Option<&str>, selector: &str) -> Result<Vec<String>> {
        let path = parent.map_or_else(
            || "/elements".to_owned(),
            |id| format!("/element/{id}/elements"),
        );
        let nodes = self
            .command(
                Method::POST,
                &path,
                Some(json!({"using":"css selector","value":selector})),
            )
            .await?;
        nodes
            .as_array()
            .context("missing elements")?
            .iter()
            .map(|node| {
                Ok(node[ELEMENT]
                    .as_str()
                    .context("missing element ID")?
                    .to_owned())
            })
            .collect()
    }

    async fn value(&self, id: &str, suffix: &str) -> Result<Value> {
        self.command(Method::GET, &format!("/element/{id}/{suffix}"), None)
            .await
    }

    async fn attribute(&self, id: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .value(id, &format!("attribute/{key}"))
            .await?
            .as_str()
            .map(str::to_owned))
    }

    async fn displayed(&self, id: &str) -> Result<bool> {
        Ok(self
            .value(id, "displayed")
            .await?
            .as_bool()
            .unwrap_or(false))
    }

    async fn visible(&self, parent: Option<&str>, selector: &str) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for element in self.elements(parent, selector).await? {
            if self.displayed(&element).await? {
                found.push(element);
            }
        }
        Ok(found)
    }

    async fn unique(&self, parent: Option<&str>, selector: &str) -> Result<String> {
        for _ in 0..20 {
            let elements = self.visible(parent, selector).await?;
            match elements.as_slice() {
                [one] => return Ok(one.clone()),
                [] => sleep(Duration::from_millis(350)).await,
                _ => return Err(anyhow!("ambiguous UI control")),
            }
        }
        Err(anyhow!("UI control not found"))
    }

    async fn click(&self, id: &str) -> Result<()> {
        self.command(
            Method::POST,
            &format!("/element/{id}/click"),
            Some(json!({})),
        )
        .await?;
        Ok(())
    }

    async fn identify(&self, ui: &Selectors, node: &str, handle: &str) -> Result<bool> {
        let mut candidates = self.elements(Some(node), "a[href]").await?;
        candidates.push(node.to_owned());
        let mut profiles = std::collections::BTreeSet::new();
        for candidate in candidates {
            let href = self.value(&candidate, "property/href").await?;
            let Some(url) = href
                .as_str()
                .and_then(|href| Url::parse(href).ok())
                .filter(tiktok_url)
            else {
                continue;
            };
            if let Some(name) = url.path().trim_end_matches('/').strip_prefix("/@")
                && let Some(name) = crate::model::username(name)
            {
                profiles.insert(name);
            }
        }
        if !profiles.is_empty() {
            return Ok(profiles.len() == 1 && profiles.contains(handle));
        }
        if let Some(selector) = &ui.handle_field
            && let [field] = self.visible(Some(node), selector).await?.as_slice()
        {
            let text = self.value(field, "text").await?;
            return Ok(text
                .as_str()
                .and_then(|text| text.trim().strip_prefix('@'))
                .is_some_and(|name| name.eq_ignore_ascii_case(handle)));
        }
        Ok(false)
    }

    async fn person(
        &self,
        ui: &Selectors,
        parent: Option<&str>,
        selector: &str,
        handle: &str,
    ) -> Result<String> {
        for _ in 0..24 {
            let mut matching = Vec::new();
            for node in self.visible(parent, selector).await? {
                if self.identify(ui, &node, handle).await? {
                    matching.push(node);
                }
            }
            match matching.as_slice() {
                [one] => return Ok(one.clone()),
                [] => sleep(Duration::from_millis(350)).await,
                _ => return Err(anyhow!("multiple controls match the same TikTok handle")),
            }
        }
        Err(anyhow!("TikTok handle could not be verified"))
    }

    pub async fn signed_in(&self, ui: &Selectors) -> Result<()> {
        let opened = self.goto(MESSAGES).await;
        self.check_for_verification().await?;
        opened?;
        let messages = self.unique(None, &ui.signed_in).await;
        self.check_for_verification().await?;
        messages?;
        ensure!(
            self.current_url().await?.path().trim_end_matches('/') == "/messages",
            "TikTok messages are unavailable"
        );
        Ok(())
    }

    async fn open_chat(&self, ui: &Selectors, handle: &str) -> Result<String> {
        self.signed_in(ui)
            .await
            .context("open authenticated Messages page")?;
        self.select_chat(ui, handle).await
    }

    async fn select_chat(&self, ui: &Selectors, handle: &str) -> Result<String> {
        let mut selected = false;
        if self.current_url().await?.path().trim_end_matches('/') == "/messages" {
            let mut rows = Vec::new();
            for node in self.visible(None, &ui.chat_row).await? {
                if self.identify(ui, &node, handle).await? {
                    rows.push(node);
                }
            }
            ensure!(rows.len() <= 1, "multiple chats match the recipient");
            if let [row] = rows.as_slice() {
                self.click(row).await?;
                selected = true;
            }
        }
        if !selected {
            if let Some(profile) = &ui.profile_lookup {
                self.open_profile_message(profile, handle)
                    .await
                    .context("open Message from verified profile")?;
            } else {
                let row = self.person(ui, None, &ui.chat_row, handle).await?;
                self.click(&row).await?;
            }
        }
        let header = self
            .person(ui, None, &ui.chat_header, handle)
            .await
            .context("verify exact handle in opened chat header")?;
        ensure!(
            self.current_url().await?.path().trim_end_matches('/') == "/messages",
            "unexpected TikTok chat page"
        );
        Ok(header)
    }

    async fn open_profile_message(&self, profile: &ProfileLookup, handle: &str) -> Result<()> {
        let path = format!("/@{handle}");
        let navigation = match self.current_url().await {
            Ok(url) if url.path().trim_end_matches('/').eq_ignore_ascii_case(&path) => Ok(url),
            _ => self.goto(&format!("https://www.tiktok.com{path}")).await,
        };
        self.check_for_verification().await?;
        let url = navigation?;
        ensure!(
            url.path().trim_end_matches('/').eq_ignore_ascii_case(&path),
            "unexpected TikTok profile"
        );
        let mut verified = false;
        for _ in 0..24 {
            self.check_for_verification().await?;
            if let [field] = self.visible(None, &profile.handle).await?.as_slice()
                && self
                    .value(field, "text")
                    .await?
                    .as_str()
                    .is_some_and(|text| {
                        text.trim()
                            .trim_start_matches('@')
                            .eq_ignore_ascii_case(handle)
                    })
            {
                verified = true;
                break;
            }
            sleep(Duration::from_millis(350)).await;
        }
        ensure!(verified, "TikTok profile handle could not be verified");
        let button = self.unique(None, &profile.message_button).await;
        self.check_for_verification().await?;
        let before = self.command(Method::GET, "/window/handles", None).await?;
        let clicked = self.click(&button?).await;
        self.check_for_verification().await?;
        clicked.context("click the profile Message button")?;
        for _ in 0..22 {
            self.check_for_verification().await?;
            if self
                .current_url()
                .await
                .is_ok_and(|url| url.path().trim_end_matches('/') == "/messages")
            {
                return Ok(());
            }
            let after = self.command(Method::GET, "/window/handles", None).await?;
            let next: Vec<_> = after
                .as_array()
                .context("missing windows")?
                .iter()
                .filter(|handle| {
                    before
                        .as_array()
                        .is_none_or(|original| !original.contains(handle))
                })
                .collect();
            match next.as_slice() {
                [window] => {
                    self.command(Method::POST, "/window", Some(json!({"handle":window})))
                        .await?;
                }
                [] => {}
                _ => return Err(anyhow!("profile opened multiple windows")),
            }
            sleep(Duration::from_millis(400)).await;
        }
        Err(anyhow!(
            "TikTok did not open Messages from the verified profile"
        ))
    }

    async fn check_for_verification(&self) -> Result<()> {
        if !self
            .visible(None, ".captcha-verify-container, #captcha-verify-container")
            .await?
            .is_empty()
        {
            return Err(VerificationRequired.into());
        }
        Ok(())
    }

    async fn streak_in_chat(&self, ui: &Selectors, header: &str) -> Result<Streak> {
        let found = self.visible(Some(header), &ui.streak_badge).await?;
        if let [badge] = found.as_slice() {
            for attr in ["aria-label", "title"] {
                if let Some(days) = self
                    .attribute(badge, attr)
                    .await?
                    .as_deref()
                    .and_then(parse_days)
                {
                    return Ok(Streak::Days(days));
                }
            }
            let label = self.value(badge, "text").await?;
            return Ok(label
                .as_str()
                .and_then(parse_days)
                .map_or(Streak::Unavailable, Streak::Days));
        }
        if found.is_empty()
            && let Some(selector) = &ui.no_streak
            && self.visible(Some(header), selector).await?.len() == 1
        {
            return Ok(Streak::Absent);
        }
        Ok(Streak::Unavailable)
    }

    pub async fn streak(&self, ui: &Selectors, handle: &str) -> Result<Streak> {
        let header = self.open_chat(ui, handle).await?;
        self.streak_in_chat(ui, &header).await
    }

    pub async fn choose_video(&self, seed: usize) -> Result<String> {
        self.goto("https://www.tiktok.com/").await?;
        for _ in 0..10 {
            let links = self.visible(None, "a[href*='/video/']").await?;
            let mut candidates = Vec::new();
            for node in links {
                let href = self.value(&node, "property/href").await?;
                if let Some(video) = href.as_str().and_then(video_url)
                    && !candidates.contains(&video)
                {
                    candidates.push(video);
                }
            }
            if !candidates.is_empty() {
                return Ok(candidates.swap_remove(seed % candidates.len()));
            }
            sleep(Duration::from_millis(450)).await;
        }
        Err(anyhow!("no visible video links on the TikTok feed"))
    }

    pub async fn diagnose_chat(&self, ui: &Selectors, handle: &str) -> Result<()> {
        self.open_chat(ui, handle)
            .await
            .map_err(|error| anyhow!("{error:#}"))?;
        let input = ui
            .text_input
            .as_deref()
            .context("message composer selector missing")?;
        self.unique(None, input)
            .await
            .map_err(|error| anyhow!("message composer: {error:#}"))?;
        Ok(())
    }

    pub async fn test_message(
        &self,
        ui: &Selectors,
        handle: &str,
        link: Option<&str>,
    ) -> TextOutcome {
        let (Some(input), Some(_)) = (&ui.text_input, &ui.outgoing_text) else {
            return TextOutcome::ComposerUnavailable;
        };
        let mut failure = TextOutcome::SessionUnavailable;
        let mut opened = false;
        // Only retry navigation. After a composer receives text, never repeat the operation.
        for _ in 0..2 {
            match self.signed_in(ui).await {
                Ok(()) => match self.select_chat(ui, handle).await {
                    Ok(_) => {
                        opened = true;
                        break;
                    }
                    Err(error) if error.is::<VerificationRequired>() => {
                        return TextOutcome::VerificationRequired;
                    }
                    Err(error) => {
                        eprintln!("text test preflight: {error:#}");
                        failure = TextOutcome::ChatUnavailable;
                    }
                },
                Err(error) if error.is::<VerificationRequired>() => {
                    return TextOutcome::VerificationRequired;
                }
                Err(error) => {
                    eprintln!("text test preflight: authenticated Messages unavailable: {error:#}");
                }
            }
        }
        if !opened {
            return failure;
        }
        self.send_test_text(ui, handle, input, link).await
    }

    async fn send_test_text(
        &self,
        ui: &Selectors,
        handle: &str,
        input: &str,
        link: Option<&str>,
    ) -> TextOutcome {
        let message = match link {
            Some(url) => match self.wait_outgoing_text(ui, url).await {
                Ok(true) => return TextOutcome::AlreadyPresent,
                Ok(false) => url.to_owned(),
                Err(error) if error.is::<VerificationRequired>() => {
                    return TextOutcome::VerificationRequired;
                }
                Err(_) => return TextOutcome::Unconfirmed,
            },
            None => new_test_message(),
        };
        self.send_text(ui, handle, input, message).await
    }

    async fn send_text(
        &self,
        ui: &Selectors,
        handle: &str,
        input: &str,
        message: String,
    ) -> TextOutcome {
        let Ok(composer) = self.unique(None, input).await else {
            return TextOutcome::ComposerUnavailable;
        };
        let Ok(initial) = self.draft(&composer).await else {
            return TextOutcome::ComposerUnavailable;
        };
        if !initial.trim().is_empty() {
            return TextOutcome::ComposerUnavailable;
        }
        if self.keys(&composer, &message).await.is_err()
            || !self
                .draft(&composer)
                .await
                .is_ok_and(|text| text.trim() == message)
        {
            return TextOutcome::ComposerUnavailable;
        }
        if self
            .person(ui, None, &ui.chat_header, handle)
            .await
            .is_err()
            || !self
                .current_url()
                .await
                .is_ok_and(|url| url.path().trim_end_matches('/') == "/messages")
        {
            return TextOutcome::ChatUnavailable;
        }

        match self.check_for_verification().await {
            Ok(()) => {}
            Err(error) if error.is::<VerificationRequired>() => {
                return TextOutcome::VerificationRequired;
            }
            Err(_) => return TextOutcome::ChatUnavailable,
        }
        let submitted = if let Some(selector) = &ui.text_send_button {
            let Ok(button) = self.unique(None, selector).await else {
                return TextOutcome::ComposerUnavailable;
            };
            self.click(&button).await
        } else {
            self.keys(&composer, "\u{e007}").await
        };
        if submitted.is_err() {
            return TextOutcome::Unconfirmed;
        }
        // Keep the tab alive while the web app processes the send action.
        for _ in 0..12 {
            sleep(Duration::from_millis(500)).await;
            if self
                .has_outgoing_text(
                    ui.outgoing_text.as_deref().unwrap_or(""),
                    ui.outgoing_text_direction.as_deref(),
                    &message,
                )
                .await
                .unwrap_or(false)
            {
                break;
            }
        }
        TextOutcome::Submitted(message)
    }

    pub async fn test_message_in_history(
        &self,
        ui: &Selectors,
        handle: &str,
        message: &str,
    ) -> Result<bool> {
        self.open_chat(ui, handle).await?;
        let matched = self.wait_outgoing_text(ui, message).await?;
        self.person(ui, None, &ui.chat_header, handle).await?;
        Ok(matched)
    }

    async fn wait_outgoing_text(&self, ui: &Selectors, message: &str) -> Result<bool> {
        let selector = ui
            .outgoing_text
            .as_deref()
            .context("missing outgoing text selector")?;
        for _ in 0..8 {
            self.check_for_verification().await?;
            if self
                .has_outgoing_text(selector, ui.outgoing_text_direction.as_deref(), message)
                .await?
            {
                return Ok(true);
            }
            sleep(Duration::from_millis(450)).await;
        }
        Ok(false)
    }

    async fn keys(&self, id: &str, text: &str) -> Result<()> {
        self.command(
            Method::POST,
            &format!("/element/{id}/value"),
            Some(json!({"text": text})),
        )
        .await?;
        Ok(())
    }

    async fn draft(&self, id: &str) -> Result<String> {
        if let Some(value) = self.value(id, "property/value").await?.as_str() {
            return Ok(value.to_owned());
        }
        let value = self.value(id, "text").await?;
        Ok(value.as_str().unwrap_or_default().to_owned())
    }

    async fn has_outgoing_text(
        &self,
        selector: &str,
        direction: Option<&str>,
        message: &str,
    ) -> Result<bool> {
        let result = self.command(Method::POST, "/execute/sync", Some(json!({
            "script": r#"
                const [selector, direction, expected] = arguments;
                const normalize = value => value.trim().replace(/\s+/gu, " ");
                const isVideo = expected.startsWith("https://") && !expected.includes(" ");
                return Array.from(document.querySelectorAll(selector)).some(row => {
                    const style = getComputedStyle(row);
                    if (!row.getClientRects().length || style.visibility !== "visible" ||
                        (direction && style.flexDirection !== direction)) return false;
                    const text = normalize(row.innerText);
                    if (text === expected || row.innerText.split("\n").some(line => normalize(line) === expected)) return true;
                    if (!isVideo) return false;
                    return text.split(" ").includes(expected) || Array.from(row.querySelectorAll("a[href]")).some(link => {
                        const url = new URL(link.href);
                        return url.origin + url.pathname === expected;
                    });
                });
            "#,
            "args":[selector, direction, message]
        }))).await?;
        result.as_bool().context("missing outgoing message check")
    }

    async fn matching_messages(&self, ui: &Selectors, video: Option<&str>) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for node in self.visible(None, &ui.outgoing_message).await? {
            for anchor in self.elements(Some(&node), "a[href]").await? {
                let href = self.value(&anchor, "property/href").await?;
                if let Some(link) = href.as_str().and_then(video_url)
                    && video.is_none_or(|video| link == video)
                {
                    let id = self
                        .attribute(&node, &ui.message_id_attribute)
                        .await?
                        .filter(|id| !id.is_empty())
                        .context("outgoing message has no stable ID")?;
                    ensure!(!ids.contains(&id), "duplicate outgoing message IDs");
                    ids.push(id);
                    break;
                }
            }
        }
        Ok(ids)
    }

    pub async fn prepare_delivery(
        &self,
        ui: &Selectors,
        handle: &str,
        video: &str,
        day: chrono::NaiveDate,
    ) -> Result<PreparedDelivery> {
        if let (Some(input), Some(_)) = (&ui.text_input, &ui.outgoing_text) {
            self.diagnose_chat(ui, handle).await?;
            return Ok(PreparedDelivery::Message {
                input: input.clone(),
                message: format!("{video} · {day}"),
            });
        }
        Ok(PreparedDelivery::Share(
            self.prepare_share(ui, handle, video).await?,
        ))
    }

    pub async fn deliver(
        &self,
        ui: &Selectors,
        prepared: PreparedDelivery,
        handle: &str,
        video: &str,
    ) -> Result<(bool, Streak)> {
        match prepared {
            PreparedDelivery::Share(share) => self.send(ui, share, handle, video).await,
            PreparedDelivery::Message { input, message } => {
                let TextOutcome::Submitted(message) =
                    self.send_text(ui, handle, &input, message).await
                else {
                    return Err(anyhow!("could not submit video link in Messages"));
                };
                let confirmed = self.test_message_in_history(ui, handle, &message).await?;
                let header = self.person(ui, None, &ui.chat_header, handle).await?;
                let observed = self
                    .streak_in_chat(ui, &header)
                    .await
                    .unwrap_or(Streak::Unavailable);
                Ok((confirmed, observed))
            }
        }
    }

    pub async fn prepare_share(
        &self,
        ui: &Selectors,
        handle: &str,
        video: &str,
    ) -> Result<PreparedShare> {
        self.prepare_share_target(ui, handle, Some(video))
            .await
            .map(|(prepared, _)| prepared)
    }

    async fn prepare_share_target(
        &self,
        ui: &Selectors,
        handle: &str,
        requested: Option<&str>,
    ) -> Result<(PreparedShare, String)> {
        self.open_chat(ui, handle).await?;
        let before = self.matching_messages(ui, requested).await?;
        let video = if let Some(video) = requested {
            let loaded = self.goto(video).await?;
            self.check_for_verification().await?;
            if video_url(loaded.as_str()).as_deref() != Some(video) {
                let (entry, _) = self.find_video_link(Some(video)).await?;
                self.click(&entry).await?;
            }
            video.to_owned()
        } else {
            let (entry, video) = self.find_video_link(None).await?;
            self.click(&entry).await?;
            video
        };
        let mut matched = false;
        for _ in 0..15 {
            self.check_for_verification().await?;
            if self
                .current_url()
                .await
                .is_ok_and(|url| video_url(url.as_str()).as_deref() == Some(video.as_str()))
            {
                matched = true;
                break;
            }
            sleep(Duration::from_millis(350)).await;
        }
        ensure!(matched, "TikTok did not open the requested video");
        if let Some(selector) = &ui.share_popover
            && self.visible(None, &ui.share_button).await?.is_empty()
        {
            self.click(&self.unique(None, selector).await?).await?;
        }
        self.click(&self.unique(None, &ui.share_button).await?)
            .await?;
        self.check_for_verification().await?;
        let dialog = self.unique(None, &ui.share_dialog).await?;
        if let Some(selector) = &ui.share_search {
            let search = self.unique(Some(&dialog), selector).await?;
            self.command(
                Method::POST,
                &format!("/element/{search}/value"),
                Some(json!({"text":handle})),
            )
            .await?;
        }
        let recipient = match self
            .person(ui, Some(&dialog), &ui.recipient_row, handle)
            .await
        {
            Ok(recipient) => recipient,
            Err(error) => {
                self.check_for_verification().await?;
                return Err(error.context(ShareRecipientUnverified));
            }
        };
        ensure!(
            self.visible(Some(&dialog), &ui.recipient_selected)
                .await?
                .is_empty(),
            "a recipient was already selected"
        );
        self.click(&recipient).await?;
        let prepared = PreparedShare { dialog, before };
        self.verified_send_button(ui, &prepared, handle, &video)
            .await?;
        Ok((prepared, video))
    }

    async fn find_video_link(&self, video: Option<&str>) -> Result<(String, String)> {
        self.goto("https://www.tiktok.com/explore").await?;
        for _ in 0..10 {
            self.check_for_verification().await?;
            let links = self.command(Method::POST, "/execute/sync", Some(json!({
                "script": r#"return Array.from(document.querySelectorAll("a[href*='/video/']")).filter(a => a.getClientRects().length && getComputedStyle(a).visibility === "visible").map(a => ({ node:a, url:a.href }));"#,
                "args":[]
            }))).await?;
            for link in links.as_array().context("missing Explore links")? {
                if let Some(url) = link["url"].as_str().and_then(video_url)
                    && video.is_none_or(|video| url == video)
                    && let Some(element) = link["node"][ELEMENT].as_str()
                {
                    return Ok((element.to_owned(), url));
                }
            }
            sleep(Duration::from_millis(450)).await;
        }
        Err(anyhow!(
            "the requested video was unavailable in the web interface"
        ))
    }

    async fn verified_send_button(
        &self,
        ui: &Selectors,
        prepared: &PreparedShare,
        handle: &str,
        video: &str,
    ) -> Result<String> {
        let dialog = &prepared.dialog;
        let selected = self.unique(Some(dialog), &ui.recipient_selected).await?;
        ensure!(
            self.identify(ui, &selected, handle).await?,
            "could not verify the single selected recipient"
        );
        ensure!(
            video_url(self.current_url().await?.as_str()).as_deref() == Some(video),
            "video changed"
        );
        self.unique(Some(dialog), &ui.send_button).await
    }

    pub async fn send(
        &self,
        ui: &Selectors,
        prepared: PreparedShare,
        handle: &str,
        video: &str,
    ) -> Result<(bool, Streak)> {
        self.check_for_verification().await?;
        let button = self
            .verified_send_button(ui, &prepared, handle, video)
            .await?;
        self.click(&button).await?;
        let header = self.open_chat(ui, handle).await?;
        let mut confirmed = false;
        for _ in 0..8 {
            if self
                .matching_messages(ui, Some(video))
                .await?
                .iter()
                .any(|id| !prepared.before.contains(id))
            {
                confirmed = true;
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
        let streak = self
            .streak_in_chat(ui, &header)
            .await
            .unwrap_or(Streak::Unavailable);
        Ok((confirmed, streak))
    }
}

pub fn clean_cookies(input: &[Value]) -> Vec<Value> {
    input
        .iter()
        .filter_map(|cookie| {
            let parsed;
            let domain = if let Some(domain) = cookie["domain"].as_str() {
                domain
            } else {
                parsed = Url::parse(cookie["url"].as_str()?).ok()?;
                if parsed.scheme() != "https"
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.port().is_some()
                {
                    return None;
                }
                parsed.host_str()?
            };
            let host = domain.strip_prefix('.').unwrap_or(domain);
            if (host != "tiktok.com" && !host.ends_with(".tiktok.com"))
                || !host.bytes().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-')
                })
            {
                return None;
            }
            cookie["name"].as_str()?;
            cookie["value"].as_str()?;
            let mut cleaned = cookie.as_object()?.clone();
            cleaned.retain(|key, _| COOKIE_FIELDS.contains(&key.as_str()));
            if !domain.starts_with('.') {
                cleaned.remove("domain");
                cleaned.insert("url".into(), json!(format!("https://{host}/")));
            }
            if cleaned
                .get("expires")
                .and_then(Value::as_f64)
                .is_some_and(|expires| expires <= 0.0)
            {
                cleaned.remove("expires");
            }
            Some(Value::Object(cleaned))
        })
        .collect()
}

fn parse_days(text: &str) -> Option<u32> {
    let mut numbers = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty());
    let days = numbers.next()?.parse().ok()?;
    (days > 0 && numbers.next().is_none()).then_some(days)
}

pub async fn capture(http: &Client, endpoint: &str, admin: &str) -> Result<()> {
    let mut url = Url::parse(endpoint)?;
    ensure!(
        (url.scheme() == "https"
            || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1")))
            && url.username().is_empty()
            && url.password().is_none(),
        "capture requires HTTPS or an SSH-forwarded loopback URL"
    );
    url.set_path("/admin/session");
    url.set_query(None);
    url.set_fragment(None);
    let browser = Browser::start(false).await?;
    let result = async {
        interactive_login(&browser).await?;
        let cookies = browser.cookies().await?;
        ensure!(!cookies.is_empty(), "no TikTok cookies found");
        let response = http
            .put(url)
            .header("X-AutoTikTok-Admin-Token", admin)
            .json(&cookies)
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "session upload failed ({})",
            response.status()
        );
        println!("TikTok session uploaded.");
        Ok(())
    }
    .await;
    browser.close().await;
    result
}

async fn interactive_login(browser: &Browser) -> Result<()> {
    browser.goto(MESSAGES).await?;
    eprint!("Sign into TikTok in the opened browser, open Messages, then press Enter here: ");
    std::io::stderr().flush()?;
    std::io::stdin().read_line(&mut String::new())?;
    ensure!(
        browser.current_url().await?.path().trim_end_matches('/') == "/messages",
        "open the TikTok Messages page before continuing"
    );
    Ok(())
}

pub async fn probe(ui: &Selectors, handle: &str, video: Option<&str>) -> Result<()> {
    let browser = Browser::start(false).await?;
    let result = async {
        interactive_login(&browser).await?;
        match browser.streak(ui, handle).await? {
            Streak::Days(days) => println!("TikTok streak: {days}"),
            Streak::Absent => println!("No streak (explicit marker)."),
            Streak::Unavailable => println!("Streak unavailable in the web UI."),
        }
        if let Some(video) = video {
            browser.prepare_share(ui, handle, video).await?;
            println!("Verified the share dialog and selected recipient, with no message sent.");
        }
        Ok(())
    }
    .await;
    browser.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_on_feed_requires_session_and_chat_completion_requires_messages() {
        assert!(login_progress("/", false, false) == LoginProgress::Pending);
        assert!(login_progress("/login", true, false) == LoginProgress::Pending);
        assert!(login_progress("/", true, false) == LoginProgress::SignedInOnFeed);
        assert!(login_progress("/messages", true, false) == LoginProgress::Pending);
        assert!(login_progress("/messages", true, true) == LoginProgress::MessagesReady);
    }

    #[test]
    fn stale_chromium_singleton_links_are_recovered() {
        use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
        use std::os::unix::fs::symlink;
        let path =
            std::env::temp_dir().join(format!("autotiktok-profile-{:016x}", OsRng.next_u64()));
        fs::create_dir(&path).unwrap();
        symlink(
            "/tmp/autotiktok-missing/SingletonSocket",
            path.join("SingletonSocket"),
        )
        .unwrap();
        symlink("old-host-25", path.join("SingletonLock")).unwrap();
        symlink("old-cookie", path.join("SingletonCookie")).unwrap();
        fs::write(path.join("Preferences"), "untouched").unwrap();
        let lock = lock_profile(&path).unwrap();
        assert!(fs::symlink_metadata(path.join("SingletonLock")).is_err());
        assert_eq!(
            fs::read_to_string(path.join("Preferences")).unwrap(),
            "untouched"
        );
        assert!(lock_profile(&path).is_err());
        drop(lock);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn each_test_message_includes_a_distinct_marker() {
        let first = new_test_message();
        assert!(first.starts_with(TEST_MESSAGE));
        assert_ne!(first, new_test_message());
    }

    #[test]
    fn session_import_keeps_tiktok_scope_and_preserves_host_only_cookies() {
        let input = [
            json!({"domain":"www.tiktok.com","name":"host","value":"demo","path":"/","expires":-1,"size":4}),
            json!({"domain":".tiktok.com","name":"domain","value":"demo","path":"/","expires":2_000_000_000}),
            json!({"domain":"tiktok.com.example.org","name":"wrong","value":"demo"}),
            json!({"url":"https://example.org/","name":"wrong","value":"demo"}),
        ];
        let clean = clean_cookies(&input);
        assert_eq!(clean.len(), 2);
        assert_eq!(
            clean[0],
            json!({"url":"https://www.tiktok.com/","name":"host","value":"demo","path":"/"})
        );
        assert_eq!(clean[1], input[1]);
        assert_eq!(clean_cookies(&clean), clean);
    }

    #[test]
    fn only_an_unambiguous_positive_badge_count_is_reported() {
        assert_eq!(parse_days("42-day streak"), Some(42));
        assert_eq!(parse_days("0"), None);
        assert_eq!(parse_days("42 days, 24 hours left"), None);
        assert_eq!(parse_days(""), None);
    }
    #[tokio::test]
    #[ignore = "requires local Chrome and matching ChromeDriver"]
    async fn chromium_reads_the_recipient_streak_and_outgoing_video() {
        let browser = Browser::start(true).await.unwrap();
        let html = r#"<header id="chat">
            <a href="https://www.tiktok.com/@friend">Friend</a>
            <span id="streak" aria-label="42-day streak">42</span>
            </header>
            <article class="outgoing" data-message-id="msg1">
            <a href="https://www.tiktok.com/@author/video/123">video</a>
            </article>
            <label id="recipient"><input type="checkbox"> <span class="handle">@friend</span></label>
            <div id="editor" role="textbox" contenteditable="true"></div>
            <div id="messages"><p class="text-row" style="display:flex;flex-direction:row">Тестовое сообщение от бота.</p></div>
            <script>
            document.querySelector('#editor').addEventListener('keydown', (event) => {
              if (event.key !== 'Enter') return;
              event.preventDefault();
              const row = document.createElement('p');
              row.className = 'text-row';
              row.style.cssText = 'display:flex;flex-direction:row-reverse';
              row.textContent = event.currentTarget.textContent;
              document.querySelector('#messages').appendChild(row);
              event.currentTarget.textContent = '';
            });
            </script>
        "#;
        let url = format!(
            "data:text/html;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, html)
        );
        browser
            .command(Method::POST, "/url", Some(json!({"url":url})))
            .await
            .unwrap();
        let selectors = Selectors::parse(include_str!("../selectors.example.json"));
        let ui = Selectors {
            streak_badge: "#streak".into(),
            handle_field: Some(".handle".into()),
            outgoing_message: ".outgoing".into(),
            ..selectors.unwrap()
        };
        let header = browser.person(&ui, None, "#chat", "friend").await.unwrap();
        assert!(matches!(
            browser.streak_in_chat(&ui, &header).await.unwrap(),
            Streak::Days(42)
        ));
        let row = browser
            .person(&ui, None, "#recipient", "friend")
            .await
            .unwrap();
        let checkbox = browser.unique(Some(&row), "input").await.unwrap();
        browser.click(&checkbox).await.unwrap();
        assert_eq!(
            browser.value(&checkbox, "property/checked").await.unwrap(),
            true
        );
        browser.check_for_verification().await.unwrap();
        browser.command(Method::POST, "/execute/sync", Some(json!({
            "script":"const modal = document.createElement('div'); modal.className = 'captcha-verify-container'; modal.textContent = 'Verification'; document.body.appendChild(modal);",
            "args":[]
        }))).await.unwrap();
        assert!(
            browser
                .check_for_verification()
                .await
                .unwrap_err()
                .is::<VerificationRequired>()
        );
        let editor = browser.unique(None, "#editor").await.unwrap();
        browser.keys(&editor, TEST_MESSAGE).await.unwrap();
        assert_eq!(browser.draft(&editor).await.unwrap(), TEST_MESSAGE);
        assert!(
            !browser
                .has_outgoing_text(".text-row", Some("row-reverse"), TEST_MESSAGE)
                .await
                .unwrap()
        );
        browser.keys(&editor, "\u{e007}").await.unwrap();
        assert!(
            browser
                .has_outgoing_text(".text-row", Some("row-reverse"), TEST_MESSAGE)
                .await
                .unwrap()
        );
        let matching = browser
            .matching_messages(&ui, Some("https://www.tiktok.com/@author/video/123"))
            .await
            .unwrap();
        assert_eq!(matching, ["msg1"]);
        let cookies = clean_cookies(&[
            json!({"domain":"www.tiktok.com","path":"/","name":"smoke_test","value":"demo","secure":true,"httpOnly":true}),
        ]);
        browser.restore(&cookies).await.unwrap();
        assert!(
            browser
                .cookies()
                .await
                .unwrap()
                .iter()
                .any(|cookie| cookie["name"] == "smoke_test")
        );
        browser.close().await;
    }
}
