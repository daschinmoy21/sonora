//! The slskd REST API: signing in, searches, and downloads.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// How long one request to slskd may take. Searches themselves run on slskd, not in a request.
const REQUEST_WAIT: Duration = Duration::from_secs(20);
/// How long slskd keeps a search listening for answers.
const SEARCH_WAIT: Duration = Duration::from_secs(20);
/// Most answers worth reading for one search; past this slskd stops collecting.
const RESPONSE_LIMIT: u32 = 120;

fn http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(REQUEST_WAIT)
            .build()
            .unwrap_or_default()
    })
}

/// Where slskd answers and the web sign-in it asks for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub server: String,
    pub username: String,
    pub password: String,
}

/// One slskd, signed in on first use and again whenever its session lapses.
pub struct Client {
    root: String,
    login: Login,
    token: Mutex<Option<String>>,
}

impl Client {
    pub fn new(login: Login) -> Self {
        Self {
            root: root(&login.server),
            login,
            token: Mutex::new(None),
        }
    }

    /// Signs in and says whether slskd is connected to the Soulseek network.
    pub async fn check(&self) -> Result<bool> {
        self.sign_in().await?;
        let application: Application = self.call(Method::GET, "/application", None::<()>).await?;
        Ok(application.server.is_logged_in)
    }

    /// Starts a search on slskd and answers its id. Read what it found with [`Self::search`].
    pub async fn start_search(&self, text: &str) -> Result<String> {
        let id = guid();
        let body = StartSearch {
            id: id.clone(),
            search_text: text.trim().to_owned(),
            search_timeout: SEARCH_WAIT.as_millis() as u64,
            response_limit: RESPONSE_LIMIT,
        };
        let _: serde_json::Value = self.call(Method::POST, "/searches", Some(body)).await?;
        Ok(id)
    }

    /// What search `id` has found so far, and whether it has finished.
    pub async fn search(&self, id: &str) -> Result<Search> {
        self.call(
            Method::GET,
            &format!("/searches/{id}?includeResponses=true"),
            None::<()>,
        )
        .await
    }

    /// Forgets search `id` on slskd.
    pub async fn forget_search(&self, id: &str) -> Result<()> {
        self.call_empty(Method::DELETE, &format!("/searches/{id}"), None::<()>)
            .await
    }

    /// Asks `username` for `files`, each a path as their share names it and its size in bytes.
    pub async fn download(&self, username: &str, files: &[(String, u64)]) -> Result<()> {
        let body: Vec<Wanted> = files
            .iter()
            .map(|(filename, size)| Wanted {
                filename: filename.clone(),
                size: *size,
            })
            .collect();
        let path = format!("/transfers/downloads/{}", encode(username));
        self.call_empty(Method::POST, &path, Some(body)).await
    }

    /// Every download slskd holds, newest requests last.
    pub async fn downloads(&self) -> Result<Vec<Transfer>> {
        let users: Vec<UserTransfers> = self
            .call(Method::GET, "/transfers/downloads", None::<()>)
            .await?;
        let mut transfers: Vec<Transfer> = users
            .into_iter()
            .flat_map(|user| user.directories)
            .flat_map(|directory| directory.files)
            .map(Transfer::from)
            .collect();
        transfers.sort_by(|a, b| a.requested_at.cmp(&b.requested_at));
        Ok(transfers)
    }

    /// Stops download `id` from `username`, or clears it from the list once it has ended.
    pub async fn cancel(&self, username: &str, id: &str) -> Result<()> {
        let path = format!("/transfers/downloads/{}/{id}?remove=true", encode(username));
        self.call_empty(Method::DELETE, &path, None::<()>).await
    }

    async fn sign_in(&self) -> Result<String> {
        if self.root.is_empty() {
            bail!("no slskd address is set");
        }
        let answer = http()
            .post(format!("{}/api/v0/session", self.root))
            .json(&serde_json::json!({
                "username": self.login.username,
                "password": self.login.password,
            }))
            .send()
            .await
            .context("cannot reach slskd")?;
        match answer.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                bail!("slskd refused the username or password")
            }
            status if !status.is_success() => bail!("slskd answered {status} to the sign-in"),
            _ => {}
        }
        let session: Session = answer.json().await.context("slskd sent no session")?;
        *self.token.lock().unwrap() = Some(session.token.clone());
        Ok(session.token)
    }

    async fn send<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
    ) -> Result<reqwest::Response> {
        let held = self.token.lock().unwrap().clone();
        let token = match held {
            Some(token) => token,
            None => self.sign_in().await?,
        };
        let request = |token: &str| {
            let request = http()
                .request(method.clone(), format!("{}/api/v0{path}", self.root))
                .bearer_auth(token);
            match &body {
                Some(body) => request.json(body),
                None => request,
            }
        };
        let mut answer = request(&token).send().await.context("cannot reach slskd")?;
        // A session slskd has dropped, as after a restart, is opened again once.
        if answer.status() == StatusCode::UNAUTHORIZED {
            let token = self.sign_in().await?;
            answer = request(&token).send().await.context("cannot reach slskd")?;
        }
        let status = answer.status();
        if !status.is_success() {
            let detail = answer.text().await.unwrap_or_default();
            bail!("slskd answered {status} to {path}: {}", detail.trim());
        }
        Ok(answer)
    }

    async fn call<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
    ) -> Result<T> {
        let answer = self.send(method, path, body).await?;
        let text = answer.text().await.context("slskd sent nothing")?;
        let text = if text.trim().is_empty() {
            "null"
        } else {
            &text
        };
        serde_json::from_str(text).with_context(|| format!("cannot read slskd's answer to {path}"))
    }

    async fn call_empty<B: Serialize>(
        &self,
        method: Method,
        path: &str,
        body: Option<B>,
    ) -> Result<()> {
        self.send(method, path, body).await.map(drop)
    }
}

/// The server address without its trailing slash, with `http://` added when no scheme is given,
/// since slskd is most often reached on a private network.
fn root(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix("/api/v0").unwrap_or(url);
    match url.is_empty() || url.contains("://") {
        true => url.to_owned(),
        false => format!("http://{url}"),
    }
}

/// A random version 4 GUID, the form slskd wants a search id in.
fn guid() -> String {
    let mut bytes = [0u8; 16];
    bytes.iter_mut().for_each(|byte| *byte = fastrand::u8(..));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Percent-encodes a Soulseek username for a path segment.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

// ── Wire ────────────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Session {
    token: String,
}

#[derive(Deserialize)]
struct Application {
    server: ServerState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerState {
    #[serde(default)]
    is_logged_in: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartSearch {
    id: String,
    search_text: String,
    search_timeout: u64,
    response_limit: u32,
}

#[derive(Serialize)]
struct Wanted {
    filename: String,
    size: u64,
}

/// A search and what it has found so far.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Search {
    pub id: String,
    pub search_text: String,
    pub state: String,
    pub is_complete: bool,
    pub responses: Vec<crate::folders::Response>,
}

impl Search {
    pub fn state(&self) -> SearchState {
        match () {
            _ if !self.is_complete => SearchState::Searching,
            _ if self.state.contains("Errored") => SearchState::Failed,
            _ => SearchState::Done,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchState {
    Searching,
    Done,
    Failed,
}

#[derive(Deserialize)]
struct UserTransfers {
    #[serde(default)]
    directories: Vec<DirectoryTransfers>,
}

#[derive(Deserialize)]
struct DirectoryTransfers {
    #[serde(default)]
    files: Vec<WireTransfer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct WireTransfer {
    id: String,
    username: String,
    filename: String,
    state: String,
    size: u64,
    bytes_transferred: u64,
    percent_complete: f32,
    average_speed: f32,
    exception: Option<String>,
    requested_at: Option<String>,
}

/// One file slskd is fetching, has fetched, or failed to fetch.
#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    pub id: String,
    pub username: String,
    /// The path as the peer's share names it.
    pub filename: String,
    pub state: TransferState,
    pub size: u64,
    pub transferred: u64,
    /// From 0 to 1.
    pub progress: f32,
    /// Bytes a second, averaged over the transfer.
    pub speed: f32,
    pub error: Option<String>,
    requested_at: Option<String>,
}

impl Transfer {
    /// The file's own name, without the peer's folders.
    pub fn name(&self) -> &str {
        crate::folders::split(&self.filename).1
    }
}

impl From<WireTransfer> for Transfer {
    fn from(wire: WireTransfer) -> Self {
        Self {
            state: TransferState::read(&wire.state),
            progress: (wire.percent_complete / 100.0).clamp(0.0, 1.0),
            id: wire.id,
            username: wire.username,
            filename: wire.filename,
            size: wire.size,
            transferred: wire.bytes_transferred,
            speed: wire.average_speed,
            error: wire.exception.filter(|error| !error.is_empty()),
            requested_at: wire.requested_at,
        }
    }
}

/// Where a download stands, folded from slskd's state flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferState {
    /// Waiting in the peer's queue or for a connection.
    Queued,
    Downloading,
    Done,
    Failed,
    Cancelled,
}

impl TransferState {
    fn read(state: &str) -> Self {
        match () {
            _ if state.contains("Succeeded") => Self::Done,
            _ if state.contains("Cancelled") => Self::Cancelled,
            _ if state.contains("Completed") => Self::Failed,
            _ if state.contains("InProgress") => Self::Downloading,
            _ => Self::Queued,
        }
    }

    pub fn ended(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_read_leniently() {
        assert_eq!(root("slskd.example.org/"), "http://slskd.example.org");
        assert_eq!(
            root("https://slskd.example.org/api/v0"),
            "https://slskd.example.org"
        );
        assert_eq!(root("127.0.0.1:5030"), "http://127.0.0.1:5030");
        assert_eq!(root(" "), "");
    }

    #[test]
    fn a_search_id_is_a_version_four_guid() {
        let id = guid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        assert_ne!(guid(), id);
    }

    #[test]
    fn transfer_states_fold_from_flags() {
        assert_eq!(
            TransferState::read("Completed, Succeeded"),
            TransferState::Done
        );
        assert_eq!(
            TransferState::read("Completed, Errored"),
            TransferState::Failed
        );
        assert_eq!(
            TransferState::read("Completed, TimedOut"),
            TransferState::Failed
        );
        assert_eq!(
            TransferState::read("Completed, Cancelled"),
            TransferState::Cancelled
        );
        assert_eq!(
            TransferState::read("InProgress"),
            TransferState::Downloading
        );
        assert_eq!(
            TransferState::read("Queued, Remotely"),
            TransferState::Queued
        );
        assert_eq!(TransferState::read("Requested"), TransferState::Queued);
    }

    #[test]
    fn usernames_are_encoded_for_a_path() {
        assert_eq!(encode("dj shadow/x"), "dj%20shadow%2Fx");
    }
}
