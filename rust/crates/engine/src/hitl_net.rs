//! HTTP for the approval relay, over Tor by default.
//!
//! With Tor the relay never learns the agent's or the phone's IP address, so
//! the daily mailboxes cannot be linked by network address. Each mailbox gets
//! its own circuits, so the relay cannot link two of them by a shared exit
//! either. A route that asks
//! for Tor never falls back to a direct connection. Loopback relays (local
//! development and tests) are always reached directly.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use zcash_client_backend::tor;
use zipher_hitl_protocol::{is_loopback_host, relay_host, ChannelId};

type Circuits = VecDeque<((PathBuf, ChannelId), tor::Client)>;
/// One isolated client per mailbox, reused while the mailbox is.
static CIRCUITS: tokio::sync::Mutex<Circuits> = tokio::sync::Mutex::const_new(VecDeque::new());
const MAX_CIRCUITS: usize = 32;

static TOR_CLIENTS: tokio::sync::Mutex<Option<HashMap<PathBuf, tor::Client>>> = tokio::sync::Mutex::const_new(None);

const TOR_BOOTSTRAP: Duration = Duration::from_secs(120);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOR_TIMEOUT: Duration = Duration::from_secs(30);
/// Relay replies are small; refuse anything larger.
const MAX_REPLY: usize = 256 * 1024;

async fn read_limited(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| anyhow!("Could not read the relay's reply: {e}"))? {
        if body.len() + chunk.len() > MAX_REPLY {
            return Err(anyhow!("The relay's reply is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).context("unexpected relay response")
    }
}

#[derive(Clone)]
pub enum Net {
    Direct(reqwest::Client),
    Tor(tor::Client),
}

/// Stops reading once the reply is over the limit; the caller refuses it.
async fn read_tor(mut body: Incoming) -> std::result::Result<Vec<u8>, tor::Error> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.map_err(tor::http::HttpError::from)?.into_data() {
            out.extend_from_slice(&data);
            if out.len() > MAX_REPLY {
                break;
            }
        }
    }
    Ok(out)
}

async fn tor_reply<F, E>(call: F) -> Result<Reply>
where
    F: std::future::Future<Output = std::result::Result<hyper::Response<Vec<u8>>, E>>,
    E: std::fmt::Display,
{
    let resp = tokio::time::timeout(TOR_TIMEOUT, call)
        .await
        .map_err(|_| anyhow!("The relay did not answer over Tor in time"))?
        .map_err(|e| anyhow!("Could not reach the relay over Tor: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.into_body();
    if body.len() > MAX_REPLY {
        return Err(anyhow!("The relay's reply is too large"));
    }
    Ok(Reply { status, body })
}

/// Tor state lives in `<state_dir>/tor-hitl`, separate from the wallet's own
/// Tor circuits. Bootstrapped once per process.
async fn tor_client(state_dir: &Path) -> Result<tor::Client> {
    let dir = state_dir.join("tor-hitl");
    let mut guard = TOR_CLIENTS.lock().await;
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(c) = map.get(&dir) {
        return Ok(c.clone());
    }
    tokio::fs::create_dir_all(&dir).await?;
    let client = tokio::time::timeout(
        TOR_BOOTSTRAP,
        tor::Client::create(&dir, |perms| {
            perms.ignore_prefix(&dir);
        }),
    )
    .await
    .map_err(|_| anyhow!("Connecting to Tor timed out"))?
    .map_err(|e| anyhow!("Could not connect to Tor: {e}"))?;
    map.insert(dir, client.clone());
    Ok(client)
}

impl Net {
    /// The route to one mailbox on `relay_url`.
    pub async fn for_mailbox(relay_url: &str, use_tor: bool, state_dir: &Path, mailbox: &ChannelId) -> Result<Self> {
        if !use_tor || is_loopback_host(relay_host(relay_url)?) {
            return Ok(Net::Direct(
                reqwest::Client::builder()
                    .timeout(DIRECT_TIMEOUT)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .context("HTTP client")?,
            ));
        }
        let base = tor_client(state_dir).await?;
        let key = (state_dir.to_path_buf(), *mailbox);
        let mut circuits = CIRCUITS.lock().await;
        if let Some((_, client)) = circuits.iter().find(|(k, _)| *k == key) {
            return Ok(Net::Tor(client.clone()));
        }
        let client = base.isolated_client();
        circuits.push_back((key, client.clone()));
        if circuits.len() > MAX_CIRCUITS {
            circuits.pop_front();
        }
        Ok(Net::Tor(client))
    }

    pub fn is_tor(&self) -> bool {
        matches!(self, Net::Tor(_))
    }

    pub async fn get(&self, url: &str, bearer: Option<&[u8; 32]>) -> Result<Reply> {
        let auth = bearer.map(|t| format!("Bearer {}", zipher_hitl_protocol::b64(t)));
        match self {
            Net::Direct(http) => {
                let mut req = http.get(url);
                if let Some(a) = &auth {
                    req = req.header("authorization", a);
                }
                let resp = req.send().await.map_err(|e| anyhow!("Could not reach the relay: {e}"))?;
                let status = resp.status().as_u16();
                Ok(Reply { status, body: read_limited(resp).await? })
            }
            Net::Tor(client) => {
                let uri: hyper::Uri = url.parse().context("relay URL")?;
                tor_reply(client.http_get(
                    uri,
                    |b| match &auth {
                        Some(a) => b.header("authorization", a.as_str()),
                        None => b,
                    },
                    read_tor,
                    1,
                    |r| r.is_err().then_some(tor::http::Retry::Isolated),
                ))
                .await
            }
        }
    }

    /// Send the same message until it gets through. Only for messages the relay
    /// recognises when they arrive twice.
    pub async fn post_again(&self, url: &str, bearer: &[u8; 32], json: Vec<u8>) -> Result<Reply> {
        let mut last = None;
        for wait in [0, 1, 3] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            match self.post(url, Some(bearer), Some(json.clone())).await {
                Ok(r) if r.status < 500 => return Ok(r),
                Ok(r) => last = Some(anyhow!("Relay returned {}", r.status)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("tried at least once"))
    }

    pub async fn post(&self, url: &str, bearer: Option<&[u8; 32]>, json: Option<Vec<u8>>) -> Result<Reply> {
        let auth = bearer.map(|t| format!("Bearer {}", zipher_hitl_protocol::b64(t)));
        match self {
            Net::Direct(http) => {
                let mut req = http.post(url);
                if let Some(a) = &auth {
                    req = req.header("authorization", a);
                }
                if let Some(body) = json {
                    req = req.header("content-type", "application/json").body(body);
                }
                let resp = req.send().await.map_err(|e| anyhow!("Could not reach the relay: {e}"))?;
                let status = resp.status().as_u16();
                Ok(Reply { status, body: read_limited(resp).await? })
            }
            Net::Tor(client) => {
                let uri: hyper::Uri = url.parse().context("relay URL")?;
                let has_body = json.is_some();
                let body = Full::new(Bytes::from(json.unwrap_or_default()));
                tor_reply(client.http_post(
                    uri,
                    |b| {
                        let b = match &auth {
                            Some(a) => b.header("authorization", a.as_str()),
                            None => b,
                        };
                        if has_body { b.header("content-type", "application/json") } else { b }
                    },
                    body,
                    read_tor,
                    0,
                    |_| None,
                ))
                .await
            }
        }
    }
}
