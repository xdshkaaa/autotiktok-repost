use std::net::SocketAddr;

use axum::{
    Form, Router,
    extract::State as AppState,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{App, browser::clean_cookies, internal};

const TTL_SECONDS: i64 = 10 * 60;
const FORM: &str = r#"
<h1>Вход в TikTok</h1>
<p>Вставь код из личного чата с ботом и куки своей веб-сессии TikTok.</p>
<form method="post" action="/auth">
    <label for="code">Код из /auth</label>
    <input id="code" name="code" type="password" maxlength="64" required autocomplete="off">
    <label for="cookies">Куки</label>
    <textarea id="cookies" name="cookies" rows="10" required autocomplete="off"
      placeholder="JSON из браузера или строка sessionid=…; …" spellcheck="false"></textarea>
    <button type="submit">Подключить сессию</button>
</form>
"#;

#[derive(Deserialize, Serialize)]
pub struct Grant {
    code: String,
    expires_at: i64,
}

impl Grant {
    pub fn issue() -> (String, Self) {
        let mut bytes = [0; 24];
        OsRng.fill_bytes(&mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let grant = Self {
            code: code.clone(),
            expires_at: Utc::now().timestamp() + TTL_SECONDS,
        };
        (code, grant)
    }

    fn accepts(&self, code: &str, now: i64) -> bool {
        now < self.expires_at && bool::from(self.code.as_bytes().ct_eq(code.as_bytes()))
    }
}

pub fn routes(router: Router<std::sync::Arc<App>>) -> Router<std::sync::Arc<App>> {
    router.route("/auth", get(form).post(import))
}

fn loopback_host(headers: &HeaderMap) -> Option<&str> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let socket = host.parse::<SocketAddr>().ok()?;
    (socket.ip() == std::net::Ipv4Addr::LOCALHOST).then_some(host)
}

fn page(status: StatusCode, content: &str) -> Response {
    (
        status,
        [
            ("cache-control", "no-store"),
            ("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'"),
            ("referrer-policy", "same-origin"),
            ("x-content-type-options", "nosniff"),
        ],
        Html(format!(r#"<!doctype html><html lang="ru"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Вход в TikTok</title>
<style>body{{max-width:38rem;margin:3rem auto;padding:0 1rem;font:1rem/1.5 system-ui;color-scheme:light dark}}
label{{display:block;margin-top:1rem}} input,textarea{{display:block;width:100%;box-sizing:border-box;font:inherit}}
button{{margin-top:1rem;font:inherit;padding:.45rem 1rem}}
.success{{border:1px solid #30914c;border-radius:.75rem;padding:1.25rem 1.5rem}}
.success h1{{margin-top:0}} a{{color:inherit}}</style><main>{content}</main></html>"#)),
    ).into_response()
}

async fn form(headers: HeaderMap) -> Response {
    if loopback_host(&headers).is_none() {
        return page(
            StatusCode::FORBIDDEN,
            "<p>Открой форму через локальный SSH-туннель.</p>",
        );
    }
    page(StatusCode::OK, FORM)
}

#[derive(Deserialize)]
struct Import {
    code: String,
    cookies: String,
}

async fn import(
    AppState(app): AppState<std::sync::Arc<App>>,
    headers: HeaderMap,
    Form(input): Form<Import>,
) -> Response {
    if !same_origin_submit(&headers) {
        return page(
            StatusCode::FORBIDDEN,
            "<h1>Отправка отклонена</h1><p>Открой <a href=\"/auth\">форму входа</a> напрямую в браузере через SSH-туннель и отправь её с этой же страницы.</p>",
        );
    }
    let Some(cookies) = parse_cookies(&input.cookies) else {
        return page(
            StatusCode::BAD_REQUEST,
            r#"<h1>Куки не сохранены</h1><p>Проверь формат и срок действия куки и <a href="/auth">попробуй снова</a>.</p>"#,
        );
    };
    let saved = app
        .store
        .update(|state| {
            let now = Utc::now().timestamp();
            if !state
                .auth
                .as_ref()
                .is_some_and(|grant| grant.accepts(input.code.trim(), now))
            {
                return (StatusCode::UNAUTHORIZED, false);
            }
            if state.lease_until > now {
                return (StatusCode::CONFLICT, false);
            }
            state.cookies.clone_from(&cookies);
            state.warned_day = None;
            state.auth = None;
            (StatusCode::OK, true)
        })
        .await;
    match saved {
        Ok(StatusCode::OK) => {
            confirm_import(&app);
            page(
                StatusCode::OK,
                "<section class=\"success\"><h1>✓ Куки сохранены</h1><p>Сессия сохранена на VPS. В Telegram отправь <strong>/check</strong>, чтобы проверить доступ к TikTok.</p><p>Эту вкладку можно закрыть.</p></section>",
            )
        }
        Ok(StatusCode::CONFLICT) => page(
            StatusCode::CONFLICT,
            "<p>Бот сейчас проверяет TikTok. Повтори попытку после завершения проверки.</p>",
        ),
        Ok(_) => page(
            StatusCode::UNAUTHORIZED,
            r#"<h1>Код не принят</h1><p>Запроси новый код командой /auth в Telegram и <a href="/auth">открой форму снова</a>.</p>"#,
        ),
        Err(_) => page(
            internal("cookie import form"),
            "<p>Не удалось сохранить сессию. Попробуй ещё раз.</p>",
        ),
    }
}

fn same_origin_submit(headers: &HeaderMap) -> bool {
    let Some(host) = loopback_host(headers) else {
        return false;
    };
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok());
    match origin {
        Some("null") | None => site == Some("same-origin"),
        Some(value) => {
            value == format!("http://{host}") && !matches!(site, Some("cross-site" | "same-site"))
        }
    }
}

pub fn confirm_import(app: &std::sync::Arc<App>) {
    if app.bot.is_empty() {
        return;
    }
    let app = std::sync::Arc::clone(app);
    tokio::spawn(async move {
        if app
            .notify(
                "✅ Куки TikTok сохранены. Отправь /check, чтобы проверить доступ к TikTok.",
                None,
            )
            .await
            .is_err()
        {
            eprintln!("Telegram cookie import notification failed");
        }
    });
}

pub fn parse_cookies(input: &str) -> Option<Vec<Value>> {
    let input = input.trim();
    let mut entries = if input.starts_with(['[', '{']) {
        match serde_json::from_str::<Value>(input).ok()? {
            Value::Array(values) => values,
            Value::Object(mut object) => object.remove("cookies")?.as_array()?.to_vec(),
            _ => return None,
        }
    } else {
        input.strip_prefix("Cookie:").unwrap_or(input).trim().split(';')
            .filter(|pair| !pair.trim().is_empty())
            .map(|pair| {
                let (name, value) = pair.trim().split_once('=')?;
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                    || value.bytes().any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
                {
                    return None;
                }
                Some(json!({"domain":".tiktok.com","path":"/","name":name,"value":value,"secure":true,"httpOnly":true}))
            }).collect::<Option<Vec<_>>>()?
    };
    if entries.len() > 200 {
        return None;
    }
    for entry in &mut entries {
        let cookie = entry.as_object_mut()?;
        if let Some(expires) = cookie.remove("expirationDate") {
            cookie.entry("expires").or_insert(expires);
        }
        if cookie.get("hostOnly") == Some(&Value::Bool(true))
            && let Some(domain) = cookie.get_mut("domain")
            && let Some(host) = domain.as_str().and_then(|domain| domain.strip_prefix('.'))
        {
            *domain = json!(host);
        }
        if let Some(Value::String(same_site)) = cookie.remove("sameSite") {
            let mode = same_site.to_ascii_lowercase();
            if let Some(normalized) = match mode.as_str() {
                "lax" => Some("Lax"),
                "strict" => Some("Strict"),
                "none" | "no_restriction" => Some("None"),
                _ => None,
            } {
                cookie.insert("sameSite".into(), json!(normalized));
            }
        }
        if !cookie.contains_key("path") {
            cookie.insert("path".into(), json!("/"));
        }
    }
    let now = Utc::now().timestamp() as f64;
    let mut clean = clean_cookies(&entries);
    clean.retain(|cookie| {
        cookie["expires"]
            .as_f64()
            .is_none_or(|expires| expires > now)
    });
    clean
        .iter()
        .any(|cookie| {
            matches!(
                cookie["name"].as_str(),
                Some("sessionid" | "sessionid_ss" | "sid_tt")
            ) && cookie["value"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        })
        .then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_filters_foreign_cookies_and_normalizes_extension_exports() {
        let input = r#"{"cookies":[{"domain":".www.tiktok.com","name":"sessionid","value":"demo","hostOnly":true,"sameSite":"lax"},
          {"domain":"example.com","name":"sessionid","value":"foreign"}]}"#;
        let clean = parse_cookies(input).unwrap();
        assert_eq!(clean.len(), 1);
        assert_eq!(
            clean[0],
            json!({"url":"https://www.tiktok.com/","name":"sessionid","value":"demo","path":"/","sameSite":"Lax"})
        );
        assert!(parse_cookies("Cookie: sessionid=test; ttwid=demo").is_some());
        assert!(parse_cookies(r#"[{"domain":".www.tiktok.com","name":"sessionid","value":"demo","sameSite":null}]"#).is_some());
        assert!(parse_cookies("ttwid=demo").is_none());
        assert!(
            parse_cookies(
                r#"[{"domain":".tiktok.com","name":"sessionid","value":"expired","expires":1}]"#
            )
            .is_none()
        );
    }

    #[test]
    fn grant_rejects_wrong_and_expired_codes() {
        let (code, grant) = Grant::issue();
        assert!(grant.accepts(&code, grant.expires_at - 1));
        assert!(!grant.accepts(&code, grant.expires_at));
        assert!(!grant.accepts("invalid", grant.expires_at - 1));
    }
    #[test]
    fn loopback_posts_reject_cross_site_and_allow_null_origin_only_from_same_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:18780".parse().unwrap());
        headers.insert(header::ORIGIN, "null".parse().unwrap());
        assert!(!same_origin_submit(&headers));
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(same_origin_submit(&headers));
        headers.insert(header::ORIGIN, "http://localhost:18780".parse().unwrap());
        assert!(!same_origin_submit(&headers));
        headers.insert(header::ORIGIN, "http://127.0.0.1:18780".parse().unwrap());
        assert!(same_origin_submit(&headers));
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!same_origin_submit(&headers));
    }

    #[tokio::test]
    async fn successful_import_consumes_grant_and_saves_encrypted_state() {
        use std::{fs, sync::Arc};
        let (code, grant) = Grant::issue();
        let directory = std::env::temp_dir().join(format!("autotiktok-auth-test-{code}"));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("state.bin");
        let http = reqwest::Client::new();
        let app = Arc::new(App {
            store: crate::Store::local(
                http.clone(),
                path.clone(),
                &base64::engine::general_purpose::STANDARD.encode([1; 32]),
            )
            .unwrap(),
            http,
            bot: String::new(),
            owner: 1,
            webhook: String::new(),
            admin: String::new(),
            scheduler: String::new(),
            zone: chrono_tz::Asia::Novosibirsk,
            ui: crate::Selectors::parse(include_str!("../selectors.example.json")).unwrap(),
            auth_ssh: None,
            test_ready: tokio::sync::Notify::new(),
            verification: None,
            profile: None,
        });
        app.store
            .update(|state| {
                state.auth = Some(Grant {
                    code: grant.code.clone(),
                    expires_at: grant.expires_at,
                });
                ((), true)
            })
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:18780".parse().unwrap());
        headers.insert(header::ORIGIN, "null".parse().unwrap());
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        let data = || {
            Form(Import {
                code: code.clone(),
                cookies: "sessionid=synthetic-secret-marker".into(),
            })
        };
        let result = import(AppState(Arc::clone(&app)), headers.clone(), data()).await;
        assert_eq!(result.status(), StatusCode::OK);
        let result = import(AppState(Arc::clone(&app)), headers, data()).await;
        assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
        assert!(
            app.store
                .update(|state| (state.cookies.len() == 1 && state.auth.is_none(), false))
                .await
                .unwrap()
        );
        assert!(
            !fs::read(path)
                .unwrap()
                .windows(23)
                .any(|window| window == b"synthetic-secret-marker")
        );
        drop(app);
        fs::remove_dir_all(directory).unwrap();
    }
}
