use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, AeadCore, OsRng, Payload},
};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::model::State;

const OBJECT: &str = "autotiktok-state-v1";
const METADATA_TOKEN: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";

pub struct Store {
    http: Client,
    backend: Backend,
    cipher: XChaCha20Poly1305,
}

enum Backend {
    Cloud(String),
    Local {
        path: PathBuf,
        lock: std::sync::Mutex<File>,
    },
}

#[derive(Deserialize)]
struct Metadata {
    generation: String,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
}

impl Store {
    pub fn cloud(http: Client, bucket: String, key: &str) -> Result<Self> {
        ensure!(
            !bucket.is_empty()
                && bucket.bytes().all(|c| c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'-' | b'.' | b'_')),
            "invalid bucket name"
        );
        Self::new(http, Backend::Cloud(bucket), key)
    }

    pub fn local(http: Client, path: PathBuf, key: &str) -> Result<Self> {
        ensure!(path.is_absolute(), "STATE_FILE must be absolute");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .context("local state already has a running process")?;
        Self::new(
            http,
            Backend::Local {
                path,
                lock: std::sync::Mutex::new(lock),
            },
            key,
        )
    }

    fn new(http: Client, backend: Backend, key: &str) -> Result<Self> {
        let key = STANDARD
            .decode(key.trim())
            .context("STATE_KEY must be base64")?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("STATE_KEY must decode to 32 bytes"))?;
        Ok(Self {
            http,
            backend,
            cipher,
        })
    }

    pub async fn update<R>(&self, mut change: impl FnMut(&mut State) -> (R, bool)) -> Result<R> {
        let bucket = match &self.backend {
            Backend::Local { path, lock } => {
                let _guard = lock
                    .lock()
                    .map_err(|_| anyhow!("local state lock poisoned"))?;
                let mut state = match fs::read(path) {
                    Ok(bytes) => self.decode(&bytes)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => State::default(),
                    Err(error) => return Err(error.into()),
                };
                let (result, dirty) = change(&mut state);
                if dirty {
                    self.save_local(path, &state)?;
                }
                return Ok(result);
            }
            Backend::Cloud(bucket) => bucket,
        };
        let token = self
            .http
            .get(METADATA_TOKEN)
            .header("Metadata-Flavor", "Google")
            .send()
            .await?
            .error_for_status()?
            .json::<Token>()
            .await?
            .access_token;
        for _ in 0..5 {
            let Some((mut state, generation)) = self.load(bucket, &token).await? else {
                continue;
            };
            let (result, dirty) = change(&mut state);
            if !dirty || self.save(bucket, &token, &generation, &state).await? {
                return Ok(result);
            }
        }
        Err(anyhow!("concurrent updates to Cloud Storage"))
    }

    async fn load(&self, bucket: &str, token: &str) -> Result<Option<(State, String)>> {
        let url = format!("https://storage.googleapis.com/storage/v1/b/{bucket}/o/{OBJECT}");
        let response = self.http.get(&url).bearer_auth(token).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Some((State::default(), "0".into())));
        }
        let metadata: Metadata = response.error_for_status()?.json().await?;
        let response = self
            .http
            .get(&url)
            .bearer_auth(token)
            .query(&[
                ("alt", "media"),
                ("ifGenerationMatch", &metadata.generation),
            ])
            .send()
            .await?;
        if matches!(
            response.status(),
            StatusCode::PRECONDITION_FAILED | StatusCode::NOT_FOUND
        ) {
            return Ok(None);
        }
        let bytes = response.error_for_status()?.bytes().await?;
        Ok(Some((self.decode(&bytes)?, metadata.generation)))
    }

    fn decode(&self, bytes: &[u8]) -> Result<State> {
        ensure!(bytes.len() >= 24, "invalid state envelope");
        let (nonce, ciphertext) = bytes.split_at(24);
        let plaintext = self
            .cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: OBJECT.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("state authentication failed"))?;
        Ok(serde_json::from_slice(&plaintext)?)
    }

    fn encode(&self, state: &State) -> Result<Vec<u8>> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let plaintext = serde_json::to_vec(state)?;
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: OBJECT.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("state encryption failed"))?;
        Ok([nonce.as_slice(), ciphertext.as_slice()].concat())
    }

    fn save_local(&self, path: &Path, state: &State) -> Result<()> {
        let temp = path.with_extension("tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&self.encode(state)?)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(path.parent().context("missing state directory")?)?.sync_all()?;
        Ok(())
    }

    async fn save(
        &self,
        bucket: &str,
        token: &str,
        generation: &str,
        state: &State,
    ) -> Result<bool> {
        let response = self
            .http
            .post(format!(
                "https://storage.googleapis.com/upload/storage/v1/b/{bucket}/o"
            ))
            .bearer_auth(token)
            .query(&[
                ("uploadType", "media"),
                ("name", OBJECT),
                ("ifGenerationMatch", generation),
            ])
            .header("Content-Type", "application/octet-stream")
            .body(self.encode(state)?)
            .send()
            .await?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(false);
        }
        response.error_for_status()?;
        Ok(true)
    }
}
