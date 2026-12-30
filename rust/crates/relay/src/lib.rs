//! Blind relay for Zipher HITL approvals (protocol v2, and v1 for released
//! CLIs and apps that predate it).
//!
//! It stores SHA-256 hashes of each side's bearer token and opaque ciphertexts.
//! It never sees keys, pairing secrets or payment details, and it does not log
//! request bodies, tokens or client addresses. Messages live only in memory;
//! only paired channels (their token hashes) are optionally persisted so a
//! restart does not force everyone to re-pair.

pub mod push;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zipher_hitl_protocol::wire::{
    PairResponseV1, PairStep, PendingRequests, PostRequest, RegisterChannel, Revoked, WakeTarget, WorkNeeded,
    MAX_BLOB_CHARS, MAX_PAIR_CHARS,
};
use zipher_hitl_protocol::{
    pow_ok, token_matches, unb64, Sealed, Side, MAX_POW_BITS, MAX_REQUEST_TTL_SECS, REGISTER_POW_BITS,
};

pub const MAX_OPEN_REQUESTS: usize = 8;
/// Open requests plus answers waiting to be read, per mailbox.
const MAX_MESSAGES: usize = 2 * MAX_OPEN_REQUESTS;
/// Messages held in memory across all mailboxes.
const MAX_ALL_MESSAGES: usize = 20_000;
/// Beyond that, and up to this many, only mailboxes that hold nothing may post:
/// whoever fills many mailboxes cannot stop someone's single request.
const MAX_FIRST_MESSAGES: usize = 40_000;
pub const MAX_CHANNELS: usize = 100_000;
pub const UNPAIRED_TTL: Duration = Duration::from_secs(600);
/// Registrations a minute before the relay asks for more work. Each doubling
/// beyond this adds one bit, so a flood pays more instead of locking out
/// everyone else.
pub const CALM_REGISTRATIONS: u32 = 120;
/// A day's mailbox registered but never used is dropped after this long, so
/// registrations alone cannot fill the relay.
pub const UNUSED_TTL: Duration = Duration::from_secs(3600);
/// Shortest lifetime a request may have; stops a flood of instant requests.
pub const MIN_REQUEST_TTL_SECS: u64 = 60;
/// At most one wake-up push per mailbox in this window.
pub const PUSH_INTERVAL: Duration = Duration::from_secs(30);
/// A mailbox serves one day, so none is kept longer than this, used or not.
pub const DAY_TTL: Duration = Duration::from_secs(26 * 3600);
/// v1 phones prepare a week of mailboxes ahead with their wake-up target.
pub const PREPARED_TTL: Duration = Duration::from_secs(9 * 86_400);
/// Revoked mailboxes answer 410 for this long, so a phone learns it was unpaired.
pub const REVOKED_TTL_SECS: u64 = 8 * 86_400;
const BODY_LIMIT: usize = 16 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct StoredChannel {
    agent_hash: [u8; 32],
    phone_hash: [u8; 32],
    paired: bool,
    /// v1 only: wake-up target. In v2 the agent sends it with each request.
    #[serde(default)]
    push: Option<WakeTarget>,
    /// Sealed by the phone for the agent: where to send wake-ups.
    #[serde(default)]
    wake_note: Option<Sealed>,
    /// Set when either side unpaired.
    #[serde(default)]
    revoked_at: Option<u64>,
    /// Sealed proof for the other side that its peer did it.
    #[serde(default)]
    revoke_proof: Option<Sealed>,
}

struct Channel {
    stored: StoredChannel,
    created: Instant,
    last_active: Instant,
    /// Any authenticated call since registration.
    used: bool,
    /// Has held something worth keeping: a request, wake-up note or target.
    carried: bool,
    last_push: Option<Instant>,
    pair_v1: Option<PairResponseV1>,
    pair_steps: HashMap<PairStage, PairStep>,
    requests: HashMap<String, PostRequest>,
    decisions: HashMap<String, (Sealed, u64)>,
}

impl Channel {
    fn new(stored: StoredChannel, restored: bool) -> Self {
        Self {
            carried: restored && (stored.push.is_some() || stored.wake_note.is_some()),
            stored,
            created: Instant::now(),
            last_active: Instant::now(),
            used: restored,
            last_push: None,
            pair_v1: None,
            pair_steps: HashMap::new(),
            requests: HashMap::new(),
            decisions: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PairStage {
    Commit,
    Nonce,
    Reveal,
    Result,
}

impl PairStage {
    fn sender(self) -> Side {
        match self {
            Self::Commit | Self::Reveal => Side::Phone,
            Self::Nonce | Self::Result => Side::Agent,
        }
    }
    fn reader(self) -> Side {
        match self.sender() {
            Side::Agent => Side::Phone,
            Side::Phone => Side::Agent,
        }
    }
}

struct Inner {
    channels: HashMap<[u8; 16], Channel>,
    window_start: Instant,
    registrations: u32,
    last_window: u32,
    /// Messages held; exact after each sweep.
    messages: usize,
    /// Something saved to disk changed.
    dirty: bool,
}

impl Inner {
    /// Work the next registration must show.
    fn work_bits(&mut self) -> u32 {
        let minutes = self.window_start.elapsed().as_secs() / 60;
        if minutes > 0 {
            self.last_window = if minutes == 1 { self.registrations } else { 0 };
            self.registrations = 0;
            self.window_start = Instant::now();
        }
        let load = self.registrations.max(self.last_window) / CALM_REGISTRATIONS;
        // Filling the relay slowly gets more expensive too: 2 bits for each
        // quarter of it in use beyond the first.
        let quarters = (4 * self.channels.len() / MAX_CHANNELS).max(4 * self.messages / MAX_ALL_MESSAGES);
        let fill = 2 * quarters.min(4).saturating_sub(1) as u32;
        (REGISTER_POW_BITS + (u32::BITS - load.leading_zeros()) + fill).min(MAX_POW_BITS)
    }

    /// Free a place when full: a mailbox that never held anything first, then
    /// one holding no message now, since its owner simply registers it again,
    /// then the oldest unpairing record.
    fn make_room(&mut self) -> bool {
        if self.channels.len() < MAX_CHANNELS {
            return true;
        }
        let spare = |c: &Channel| match c.stored.revoked_at {
            Some(_) => Some(2),
            None if !c.carried => Some(0),
            None if c.requests.is_empty() && c.decisions.is_empty() => Some(1),
            None => None,
        };
        let found = self
            .channels
            .iter()
            .filter_map(|(id, c)| Some(((spare(c)?, c.last_active), *id)))
            .min_by_key(|(rank, _)| *rank);
        match found {
            Some((_, id)) => {
                self.channels.remove(&id);
                self.dirty = true;
                true
            }
            None => false,
        }
    }
}

#[derive(Clone)]
pub struct Relay {
    inner: Arc<Mutex<Inner>>,
    state_file: Option<PathBuf>,
    apns: Option<Arc<push::Apns>>,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn err(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

fn not_found() -> Response {
    // Unknown channel and wrong token look the same, so the relay is no oracle.
    err(StatusCode::NOT_FOUND, "not found")
}

fn bearer(headers: &HeaderMap) -> Option<Vec<u8>> {
    let v = headers.get("authorization")?.to_str().ok()?;
    let t = v.strip_prefix("Bearer ")?;
    unb64::<32>(t).ok().map(|a| a.to_vec())
}

fn valid_approval_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sealed_ok(s: &Sealed) -> bool {
    s.nonce.len() <= 64 && s.ciphertext.len() <= MAX_BLOB_CHARS
}

impl Relay {
    pub fn new(state_file: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                channels: HashMap::new(),
                window_start: Instant::now(),
                registrations: 0,
                last_window: 0,
                messages: 0,
                dirty: false,
            })),
            state_file,
            apns: None,
        }
    }

    /// Enable content-free wake-up pushes.
    pub fn with_apns(mut self, apns: push::Apns) -> Self {
        self.apns = Some(Arc::new(apns));
        self
    }

    /// Load paired channels saved by a previous run.
    pub async fn load(&self) -> anyhow::Result<usize> {
        let Some(path) = &self.state_file else { return Ok(0) };
        let data = match tokio::fs::read(path).await {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let saved: HashMap<String, StoredChannel> = serde_json::from_slice(&data)?;
        let mut inner = self.inner.lock().await;
        for (id, stored) in saved {
            let Ok(id) = unb64::<16>(&id) else { continue };
            inner.channels.insert(id, Channel::new(stored, true));
        }
        Ok(inner.channels.len())
    }

    /// Write paired and revoked mailboxes to disk if any changed. Requests are
    /// never written, and nobody waits for the disk.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let Some(path) = &self.state_file else { return Ok(()) };
        let json = {
            let mut inner = self.inner.lock().await;
            if !std::mem::take(&mut inner.dirty) {
                return Ok(());
            }
            let saved: HashMap<String, &StoredChannel> = inner
                .channels
                .iter()
                .filter(|(_, c)| c.stored.paired || c.stored.revoked_at.is_some())
                .map(|(id, c)| (zipher_hitl_protocol::b64(id), &c.stored))
                .collect();
            serde_json::to_vec(&saved)?
        };
        let path = path.clone();
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            let tmp = path.with_extension("tmp");
            let _ = std::fs::remove_file(&tmp);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })
        .await?;
        if let Err(e) = written {
            self.inner.lock().await.dirty = true;
            return Err(e.into());
        }
        Ok(())
    }

    /// Drop expired messages, abandoned pairings, idle day mailboxes and old
    /// revocations.
    pub async fn sweep(&self) {
        let now = now_unix();
        let mut inner = self.inner.lock().await;
        let before = inner.channels.len();
        inner.channels.retain(|_, c| match c.stored.revoked_at {
            Some(at) => now < at + REVOKED_TTL_SECS,
            None if !c.stored.paired => c.created.elapsed() < UNPAIRED_TTL,
            None if c.stored.push.is_some() => c.created.elapsed() < PREPARED_TTL,
            None if !c.used => c.created.elapsed() < UNUSED_TTL,
            None => c.created.elapsed() < DAY_TTL,
        });
        let mut messages = 0;
        for c in inner.channels.values_mut() {
            c.requests.retain(|_, r| r.expires_at >= now);
            c.decisions.retain(|_, (_, exp)| *exp >= now);
            messages += c.requests.len() + c.decisions.len();
        }
        inner.messages = messages;
        inner.dirty |= inner.channels.len() != before;
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/v1/channels", post(register))
            .route("/v1/channels/{c}/revoke", post(revoke))
            .route("/v1/channels/{c}/pair", post(post_pair_v1).get(get_pair_v1))
            .route("/v1/channels/{c}/pair/{stage}", post(post_pair_step).get(get_pair_step))
            .route("/v1/channels/{c}/wake", post(put_wake_note).get(get_wake_note))
            .route("/v1/channels/{c}/push", post(put_push))
            .route("/v1/channels/{c}/push/clear", post(delete_push))
            .route("/v1/channels/{c}/requests", post(post_request).get(get_requests))
            .route("/v1/channels/{c}/requests/{id}/cancel", post(cancel_request))
            .route("/v1/channels/{c}/decisions/{id}", post(post_decision).get(get_decision))
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state(self)
    }
}

/// Find a channel the caller is authorised for on the given side.
fn authed<'a>(inner: &'a mut Inner, c: &str, headers: &HeaderMap, side: Side) -> Option<&'a mut Channel> {
    let id = unb64::<16>(c).ok()?;
    let token = bearer(headers)?;
    let ch = inner.channels.get_mut(&id)?;
    let hash = match side {
        Side::Agent => &ch.stored.agent_hash,
        Side::Phone => &ch.stored.phone_hash,
    };
    if !token_matches(&token, hash) {
        return None;
    }
    ch.last_active = Instant::now();
    ch.used = true;
    Some(ch)
}

/// The mailbox was unpaired. The proof lets the caller check that its peer did
/// it; without one it must not take the relay's word.
fn gone(ch: &Channel) -> Response {
    (StatusCode::GONE, Json(Revoked { proof: ch.stored.revoke_proof.clone() })).into_response()
}

async fn register(State(relay): State<Relay>, Json(body): Json<RegisterChannel>) -> Response {
    let (Ok(id), Ok(agent_hash), Ok(phone_hash)) = (
        unb64::<16>(&body.channel_id),
        unb64::<32>(&body.agent_token_hash),
        unb64::<32>(&body.phone_token_hash),
    ) else {
        return err(StatusCode::BAD_REQUEST, "invalid channel registration");
    };
    if agent_hash == phone_hash {
        return err(StatusCode::BAD_REQUEST, "invalid channel registration");
    }
    let mut inner = relay.inner.lock().await;
    if inner.channels.contains_key(&id) {
        return err(StatusCode::CONFLICT, "channel exists");
    }
    let pow_bits = inner.work_bits();
    if !pow_ok(&id, body.pow, pow_bits) {
        let needed = WorkNeeded { error: "proof of work required".into(), pow_bits };
        return (StatusCode::FORBIDDEN, Json(needed)).into_response();
    }
    if !inner.make_room() {
        return err(StatusCode::TOO_MANY_REQUESTS, "try again later");
    }
    inner.registrations += 1;
    let stored = StoredChannel {
        agent_hash,
        phone_hash,
        paired: body.rotated,
        push: None,
        wake_note: None,
        revoked_at: None,
        revoke_proof: None,
    };
    inner.channels.insert(id, Channel::new(stored, false));
    inner.dirty |= body.rotated;
    StatusCode::CREATED.into_response()
}

// The four pairing messages. Each is written once and can be read again, so a
// lost reply does not end the pairing.
async fn post_pair_step(
    State(relay): State<Relay>,
    Path((c, stage)): Path<(String, PairStage)>,
    headers: HeaderMap,
    Json(body): Json<PairStep>,
) -> Response {
    if body.body.len() > MAX_PAIR_CHARS {
        return err(StatusCode::BAD_REQUEST, "invalid pairing message");
    }
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, stage.sender()) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    if ch.stored.paired || ch.pair_v1.is_some() || ch.pair_steps.get(&stage).is_some_and(|s| *s != body) {
        return err(StatusCode::CONFLICT, "already answered");
    }
    ch.pair_steps.insert(stage, body);
    StatusCode::CREATED.into_response()
}

async fn get_pair_step(
    State(relay): State<Relay>,
    Path((c, stage)): Path<(String, PairStage)>,
    headers: HeaderMap,
) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, stage.reader()) else { return not_found() };
    match ch.pair_steps.get(&stage) {
        Some(step) => Json(step.clone()).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn post_pair_v1(
    State(relay): State<Relay>,
    Path(c): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PairResponseV1>,
) -> Response {
    if body.phone_x25519.len() > 64 || body.phone_ed25519.len() > 64 || body.mac.len() > 64 {
        return err(StatusCode::BAD_REQUEST, "invalid pairing response");
    }
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    if ch.stored.paired || ch.pair_v1.is_some() || !ch.pair_steps.is_empty() {
        return err(StatusCode::CONFLICT, "already paired");
    }
    ch.pair_v1 = Some(body);
    StatusCode::CREATED.into_response()
}

async fn get_pair_v1(State(relay): State<Relay>, Path(c): Path<String>, headers: HeaderMap) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Agent) else { return not_found() };
    let Some(blob) = ch.pair_v1.take() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    ch.stored.paired = true;
    inner.dirty = true;
    Json(blob).into_response()
}

async fn revoke(State(relay): State<Relay>, Path(c): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    let proof = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Revoked>(&body) {
            Ok(Revoked { proof }) if proof.as_ref().is_none_or(sealed_ok) => proof,
            _ => return err(StatusCode::BAD_REQUEST, "invalid proof"),
        }
    };
    let mut inner = relay.inner.lock().await;
    let ch = match authed(&mut inner, &c, &headers, Side::Agent) {
        Some(ch) => ch,
        None => match authed(&mut inner, &c, &headers, Side::Phone) {
            Some(ch) => ch,
            None => return not_found(),
        },
    };
    ch.stored.revoked_at.get_or_insert(now_unix());
    if ch.stored.revoke_proof.is_none() {
        ch.stored.revoke_proof = proof;
    }
    ch.stored.push = None;
    ch.stored.wake_note = None;
    ch.pair_v1 = None;
    ch.pair_steps.clear();
    let removed = ch.requests.len() + ch.decisions.len();
    ch.requests.clear();
    ch.decisions.clear();
    inner.messages = inner.messages.saturating_sub(removed);
    inner.dirty = true;
    StatusCode::NO_CONTENT.into_response()
}

async fn post_request(
    State(relay): State<Relay>,
    Path(c): Path<String>,
    headers: HeaderMap,
    Json(mut body): Json<PostRequest>,
) -> Response {
    let now = now_unix();
    let wake = body.wake.take();
    if !valid_approval_id(&body.approval_id)
        || !sealed_ok(&body.sealed)
        || wake.as_ref().is_some_and(|w| w.validate().is_err())
        || body.expires_at < now + MIN_REQUEST_TTL_SECS
        || body.expires_at > now + MAX_REQUEST_TTL_SECS
    {
        return err(StatusCode::BAD_REQUEST, "invalid request");
    }
    let mut inner = relay.inner.lock().await;
    let (full, crowded) = (inner.messages >= MAX_FIRST_MESSAGES, inner.messages >= MAX_ALL_MESSAGES);
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Agent) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    if !ch.stored.paired {
        return err(StatusCode::CONFLICT, "not paired");
    }
    ch.requests.retain(|_, r| r.expires_at >= now);
    if ch.requests.contains_key(&body.approval_id) || ch.decisions.contains_key(&body.approval_id) {
        return err(StatusCode::CONFLICT, "duplicate approval id");
    }
    ch.decisions.retain(|_, (_, exp)| *exp >= now);
    let held = ch.requests.len() + ch.decisions.len();
    if full || (crowded && held > 0) || ch.requests.len() >= MAX_OPEN_REQUESTS || held >= MAX_MESSAGES {
        return err(StatusCode::TOO_MANY_REQUESTS, "too many open requests");
    }
    let expires_at = body.expires_at;
    ch.requests.insert(body.approval_id.clone(), body);
    ch.carried = true;
    let target = match ch.last_push {
        Some(at) if at.elapsed() < PUSH_INTERVAL => None,
        _ => wake.or_else(|| ch.stored.push.clone()),
    };
    if target.is_some() {
        ch.last_push = Some(Instant::now());
    }
    inner.messages += 1;
    drop(inner);

    if let (Some(apns), Some(target)) = (relay.apns.clone(), target) {
        let relay = relay.clone();
        tokio::spawn(async move {
            if apns.wake(&target, expires_at).await == push::PushOutcome::TokenGone {
                relay.forget_push(&c, &target).await;
            }
        });
    }
    StatusCode::CREATED.into_response()
}

impl Relay {
    async fn forget_push(&self, c: &str, target: &WakeTarget) {
        let Ok(id) = unb64::<16>(c) else { return };
        let mut inner = self.inner.lock().await;
        if let Some(ch) = inner.channels.get_mut(&id) {
            if ch.stored.push.as_ref() == Some(target) {
                ch.stored.push = None;
                inner.dirty = true;
            }
        }
    }
}

async fn put_push(
    State(relay): State<Relay>,
    Path(c): Path<String>,
    headers: HeaderMap,
    Json(body): Json<WakeTarget>,
) -> Response {
    if body.validate().is_err() {
        return err(StatusCode::BAD_REQUEST, "invalid push target");
    }
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    if !ch.stored.paired {
        return err(StatusCode::CONFLICT, "not paired");
    }
    ch.stored.push = Some(body);
    ch.carried = true;
    inner.dirty = true;
    StatusCode::NO_CONTENT.into_response()
}

async fn delete_push(State(relay): State<Relay>, Path(c): Path<String>, headers: HeaderMap) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    ch.stored.push = None;
    inner.dirty = true;
    StatusCode::NO_CONTENT.into_response()
}

async fn put_wake_note(
    State(relay): State<Relay>,
    Path(c): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Sealed>,
) -> Response {
    if !sealed_ok(&body) {
        return err(StatusCode::BAD_REQUEST, "invalid note");
    }
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    ch.stored.wake_note = Some(body);
    ch.carried = true;
    inner.dirty = true;
    StatusCode::NO_CONTENT.into_response()
}

async fn get_wake_note(State(relay): State<Relay>, Path(c): Path<String>, headers: HeaderMap) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Agent) else { return not_found() };
    match &ch.stored.wake_note {
        Some(note) => Json(note.clone()).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// The agent no longer needs an answer: the payment was replaced or finished.
async fn cancel_request(
    State(relay): State<Relay>,
    Path((c, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Agent) else { return not_found() };
    let removed = ch.requests.remove(&id).is_some() as usize + ch.decisions.remove(&id).is_some() as usize;
    inner.messages = inner.messages.saturating_sub(removed);
    StatusCode::NO_CONTENT.into_response()
}

async fn get_requests(State(relay): State<Relay>, Path(c): Path<String>, headers: HeaderMap) -> Response {
    let now = now_unix();
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    ch.requests.retain(|_, r| r.expires_at >= now);
    let mut requests: Vec<PostRequest> = ch.requests.values().cloned().collect();
    requests.sort_by_key(|r| r.expires_at);
    Json(PendingRequests { requests }).into_response()
}

async fn post_decision(
    State(relay): State<Relay>,
    Path((c, id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Sealed>,
) -> Response {
    if !valid_approval_id(&id) || !sealed_ok(&body) {
        return err(StatusCode::BAD_REQUEST, "invalid decision");
    }
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Phone) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    // One decision per request, and only while the request is open. The same
    // message again means the phone missed our reply.
    if let Some((earlier, _)) = ch.decisions.get(&id) {
        return if *earlier == body { StatusCode::CREATED.into_response() } else { err(StatusCode::CONFLICT, "already answered") };
    }
    let Some(req) = ch.requests.remove(&id) else { return not_found() };
    if req.expires_at < now_unix() {
        return not_found();
    }
    ch.decisions.insert(id, (body, req.expires_at));
    StatusCode::CREATED.into_response()
}

async fn get_decision(
    State(relay): State<Relay>,
    Path((c, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut inner = relay.inner.lock().await;
    let Some(ch) = authed(&mut inner, &c, &headers, Side::Agent) else { return not_found() };
    if ch.stored.revoked_at.is_some() {
        return gone(ch);
    }
    // Kept until it expires, so a lost reply does not lose the approval. The
    // agent uses it once.
    match ch.decisions.get(&id) {
        Some((sealed, exp)) if *exp >= now_unix() => Json(sealed.clone()).into_response(),
        Some(_) => not_found(),
        None if ch.requests.contains_key(&id) => StatusCode::NO_CONTENT.into_response(),
        None => not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine as _;
    use zipher_hitl_protocol::*;

    async fn call(app: &Router, method: &str, path: &str, token: Option<&[u8; 32]>, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {}", b64(t)));
        }
        let body = match body {
            Some(mut b) if method == "POST" && path == "/v1/channels" && b.get("pow").is_none() => {
                let id = B64.decode(b["channel_id"].as_str().unwrap()).unwrap_or_default();
                b["pow"] = solve_pow(&id, REGISTER_POW_BITS).into();
                Some(b)
            }
            other => other,
        };
        let req = match body {
            Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    struct Setup {
        relay: Relay,
        app: Router,
        agent: Paired,
        signer: PhoneSigner,
        day: DayKeys,
        c: String,
    }

    fn registration(id: &ChannelId, agent: &[u8; 32], phone: &[u8; 32], rotated: bool) -> serde_json::Value {
        serde_json::json!({
            "channel_id": b64(id),
            "agent_token_hash": b64(&token_hash(agent)),
            "phone_token_hash": b64(&token_hash(phone)),
            "rotated": rotated,
        })
    }

    fn step<T: serde::Serialize>(message: &T) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "body": serde_json::to_string(message).unwrap() }))
    }

    fn unstep<T: serde::de::DeserializeOwned>(v: &serde_json::Value) -> T {
        serde_json::from_str(v["body"].as_str().unwrap()).unwrap()
    }

    /// Pair through the relay, then open today's mailbox.
    async fn paired_setup_on(relay: Relay) -> Setup {
        let app = relay.clone().router();
        let secret = AgentSecret::generate();
        let offer = PairingOffer::new("https://relay.example", "agent", &secret).unwrap();
        let tokens = offer.tokens();
        let reg = registration(&offer.channel_id, &tokens.agent, &tokens.phone, false);
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg.clone())).await.0, StatusCode::CREATED);
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg)).await.0, StatusCode::CONFLICT);

        let path = |stage: &str| format!("/v1/channels/{}/pair/{stage}", b64(&offer.channel_id));
        let (a, p) = (Some(&*tokens.agent), Some(&*tokens.phone));
        let (phone, commit) = PhonePairing::start(PairingOffer::from_uri(&offer.to_uri()).unwrap());
        assert_eq!(call(&app, "GET", &path("commit"), a, None).await.0, StatusCode::NO_CONTENT);
        // Each side can only write its own messages.
        assert_eq!(call(&app, "POST", &path("commit"), a, step(&commit)).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", &path("commit"), p, step(&commit)).await.0, StatusCode::CREATED);
        assert_eq!(call(&app, "POST", &path("commit"), p, step(&commit)).await.0, StatusCode::CREATED, "retry");
        let (_, second) = PhonePairing::start(offer.clone());
        assert_eq!(call(&app, "POST", &path("commit"), p, step(&second)).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "POST", &path("nonsense"), p, step(&second)).await.0, StatusCode::BAD_REQUEST);

        let (st, got) = call(&app, "GET", &path("commit"), a, None).await;
        assert_eq!(st, StatusCode::OK);
        let (answer, nonce) = AgentPairing::answer(&offer, &unstep(&got), now_unix()).unwrap();
        assert_eq!(call(&app, "POST", &path("nonce"), a, step(&nonce)).await.0, StatusCode::CREATED);
        let (_, got) = call(&app, "GET", &path("nonce"), p, None).await;
        let (signer, theirs, reveal) = phone.reveal(&unstep(&got), now_unix()).unwrap();
        assert_eq!(call(&app, "POST", &path("reveal"), p, step(&reveal)).await.0, StatusCode::CREATED);
        let (_, got) = call(&app, "GET", &path("reveal"), a, None).await;
        let agent = answer.finish(&offer, &secret, &unstep(&got)).unwrap();
        assert_eq!(agent.code, theirs.code);
        assert_eq!(call(&app, "POST", &path("result"), a, step(&agent.result(true))).await.0, StatusCode::CREATED);
        let (_, got) = call(&app, "GET", &path("result"), p, None).await;
        assert!(verify_pair_result(theirs.confirm_key(), &unstep(&got)).unwrap());

        let day = theirs.chain.day(epoch_of(now_unix())).unwrap();
        let reg = registration(&day.channel_id, &day.agent_token, &day.phone_token, true);
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg)).await.0, StatusCode::CREATED);
        let c = b64(&day.channel_id);
        Setup { relay, app, agent, signer, day, c }
    }

    async fn paired_setup() -> Setup {
        paired_setup_on(Relay::new(None)).await
    }

    fn request_for(now: u64) -> ApprovalRequest {
        ApprovalRequest {
            approval_id: new_approval_id(),
            network: "main".into(),
            address: "u1merchant".into(),
            amount: 250_000_000,
            fee: 10_000,
            memo: None,
            context_id: Some("order-9".into()),
            tool: "propose_send".into(),
            purchase: None,
            created_at: now,
            expires_at: now + 300,
        }
    }

    #[tokio::test]
    async fn full_flow_through_the_relay() {
        let s = paired_setup().await;
        let (a, p) = (Some(&*s.day.agent_token), Some(&*s.day.phone_token));
        let now = now_unix();
        let req = request_for(now);
        let sealed = seal_request(&s.day, &req).unwrap();
        let post = serde_json::json!({"approval_id": req.approval_id, "expires_at": req.expires_at, "sealed": sealed});
        let req_path = format!("/v1/channels/{}/requests", s.c);
        assert_eq!(call(&s.app, "POST", &req_path, a, Some(post.clone())).await.0, StatusCode::CREATED);
        assert_eq!(call(&s.app, "POST", &req_path, a, Some(post)).await.0, StatusCode::CONFLICT);

        let dec_path = format!("/v1/channels/{}/decisions/{}", s.c, req.approval_id);
        assert_eq!(call(&s.app, "GET", &dec_path, a, None).await.0, StatusCode::NO_CONTENT);

        // Phone polls, decrypts and signs.
        let (st, list) = call(&s.app, "GET", &req_path, p, None).await;
        assert_eq!(st, StatusCode::OK);
        let list: PendingRequests = serde_json::from_value(list).unwrap();
        assert_eq!(list.requests.len(), 1);
        let opened = open_request(&s.day, &list.requests[0].approval_id, &list.requests[0].sealed).unwrap();
        assert_eq!(opened, req);
        let answer = |yes| {
            let d = sign_decision(&s.signer, &s.agent.agent_public, &opened, yes, now + 1);
            Some(serde_json::to_value(seal_decision(&s.day, &d).unwrap()).unwrap())
        };
        let yes = answer(true);
        assert_eq!(call(&s.app, "POST", &dec_path, p, yes.clone()).await.0, StatusCode::CREATED);
        // The same message again is a retry; another answer is refused.
        assert_eq!(call(&s.app, "POST", &dec_path, p, yes).await.0, StatusCode::CREATED);
        assert_eq!(call(&s.app, "POST", &dec_path, p, answer(false)).await.0, StatusCode::CONFLICT);

        // A lost reply does not lose the approval: it can be read again.
        for _ in 0..2 {
            let (st, got) = call(&s.app, "GET", &dec_path, a, None).await;
            assert_eq!(st, StatusCode::OK);
            let d = open_decision(&s.day, &req.approval_id, &serde_json::from_value(got).unwrap()).unwrap();
            assert!(verify_decision(&s.agent.agent_public, &s.agent.phone_signing, &req, &d, now + 2).unwrap());
        }
        let (_, list) = call(&s.app, "GET", &req_path, p, None).await;
        assert!(list["requests"].as_array().unwrap().is_empty());
        // The agent clears it once used.
        let cancel = format!("{req_path}/{}/cancel", req.approval_id);
        assert_eq!(call(&s.app, "POST", &cancel, p, None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&s.app, "POST", &cancel, a, None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&s.app, "GET", &dec_path, a, None).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn wake_notes_reach_only_the_agent_and_go_with_the_day() {
        let s = paired_setup().await;
        let (a, p) = (Some(&*s.day.agent_token), Some(&*s.day.phone_token));
        let path = format!("/v1/channels/{}/wake", s.c);
        assert_eq!(call(&s.app, "GET", &path, a, None).await.0, StatusCode::NO_CONTENT);
        let target = Some(WakeTarget { platform: "apns".into(), token: "ab".repeat(32), sandbox: false });
        let note = seal_wake(&s.day, &target).unwrap();
        assert_eq!(call(&s.app, "POST", &path, a, Some(serde_json::to_value(&note).unwrap())).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&s.app, "POST", &path, p, Some(serde_json::to_value(&note).unwrap())).await.0, StatusCode::NO_CONTENT);
        let (st, got) = call(&s.app, "GET", &path, a, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(open_wake(&s.day, &serde_json::from_value(got).unwrap()).unwrap(), target);
        let id = s.day.channel_id;
        s.relay.inner.lock().await.channels.get_mut(&id).unwrap().created -= DAY_TTL;
        s.relay.sweep().await;
        assert!(!s.relay.inner.lock().await.channels.contains_key(&id));
    }

    #[tokio::test]
    async fn a_flood_pays_more_and_cannot_lock_others_out() {
        let relay = Relay::new(None);
        let mut inner = relay.inner.lock().await;
        assert_eq!(inner.work_bits(), REGISTER_POW_BITS);
        inner.registrations = CALM_REGISTRATIONS;
        assert_eq!(inner.work_bits(), REGISTER_POW_BITS + 1);
        inner.registrations = CALM_REGISTRATIONS * 4;
        assert_eq!(inner.work_bits(), REGISTER_POW_BITS + 3);
        inner.registrations = u32::MAX;
        assert_eq!(inner.work_bits(), MAX_POW_BITS);
        // A new minute does not forget the flood; two quiet ones do.
        inner.window_start -= Duration::from_secs(61);
        assert_eq!(inner.work_bits(), MAX_POW_BITS);
        inner.window_start -= Duration::from_secs(121);
        assert_eq!(inner.work_bits(), REGISTER_POW_BITS);

        // Full of empty mailboxes: the oldest one makes room, one in use stays.
        let stored = StoredChannel {
            agent_hash: [1; 32], phone_hash: [2; 32], paired: true, push: None, wake_note: None, revoked_at: None, revoke_proof: None,
        };
        for i in 0..MAX_CHANNELS as u128 {
            inner.channels.insert(i.to_le_bytes(), Channel::new(stored.clone(), false));
        }
        let busy = 0u128.to_le_bytes();
        inner.channels.get_mut(&busy).unwrap().carried = true;
        assert!(inner.make_room());
        assert_eq!(inner.channels.len(), MAX_CHANNELS - 1);
        assert!(inner.channels.contains_key(&busy));
        // Mailboxes kept alive with a note alone make room as well.
        inner.channels.values_mut().for_each(|c| c.carried = true);
        inner.channels.insert([255; 16], Channel::new(stored.clone(), false));
        assert_eq!(inner.work_bits(), REGISTER_POW_BITS + 6, "a full relay asks for more work");
        assert!(inner.make_room() && inner.channels.len() == MAX_CHANNELS - 1);
        inner.channels.insert([254; 16], Channel::new(stored.clone(), false));
        inner.channels.values_mut().for_each(|c| c.carried = true);
        assert!(inner.make_room() && inner.channels.len() == MAX_CHANNELS - 1);
        inner.channels.clear();
        drop(inner);

        // A client that did too little work is told how much is needed.
        let app = relay.clone().router();
        relay.inner.lock().await.registrations = CALM_REGISTRATIONS;
        let day = DayChain::new(1, [3; 32]).day(1).unwrap();
        let mut reg = registration(&day.channel_id, &day.agent_token, &day.phone_token, true);
        let mut pow = solve_pow(&day.channel_id, REGISTER_POW_BITS);
        while pow_ok(&day.channel_id, pow, REGISTER_POW_BITS + 1) {
            pow = solve_pow(&day.channel_id, REGISTER_POW_BITS);
        }
        reg["pow"] = pow.into();
        let (st, body) = call(&app, "POST", "/v1/channels", None, Some(reg.clone())).await;
        assert_eq!((st, body["pow_bits"].as_u64()), (StatusCode::FORBIDDEN, Some(REGISTER_POW_BITS as u64 + 1)));
        reg["pow"] = solve_pow(&day.channel_id, REGISTER_POW_BITS + 1).into();
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg)).await.0, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn released_v1_clients_can_still_pair() {
        let app = Relay::new(None).router();
        let (c, a, p) = ([5u8; 16], [6u8; 32], [7u8; 32]);
        call(&app, "POST", "/v1/channels", None, Some(registration(&c, &a, &p, false))).await;
        let path = format!("/v1/channels/{}/pair", b64(&c));
        let blob = serde_json::json!({"phone_x25519": "x", "phone_ed25519": "y", "mac": "z"});
        assert_eq!(call(&app, "GET", &path, Some(&a), None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, "POST", &path, Some(&p), Some(blob.clone())).await.0, StatusCode::CREATED);
        assert_eq!(call(&app, "POST", &path, Some(&p), Some(blob.clone())).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "GET", &path, Some(&a), None).await, (StatusCode::OK, blob));
        assert_eq!(call(&app, "POST", &format!("/v1/channels/{}/revoke", b64(&c)), Some(&a), None).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn wrong_tokens_and_bad_input_are_rejected() {
        let s = paired_setup().await;
        let day = &s.day;
        let req_path = format!("/v1/channels/{}/requests", s.c);
        assert_eq!(call(&s.app, "GET", &req_path, None, None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&s.app, "GET", &req_path, Some(&[1u8; 32]), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&s.app, "GET", &req_path, Some(&day.agent_token), None).await.0, StatusCode::NOT_FOUND);

        let now = now_unix();
        let sealed = Sealed { nonce: b64(&[0u8; 24]), ciphertext: "A".repeat(10) };
        let too_long = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + MAX_REQUEST_TTL_SECS + 5, "sealed": sealed});
        assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(too_long)).await.0, StatusCode::BAD_REQUEST);
        let big = Sealed { nonce: b64(&[0u8; 24]), ciphertext: "A".repeat(MAX_BLOB_CHARS + 1) };
        let big = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": big});
        assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(big)).await.0, StatusCode::BAD_REQUEST);

        // A crowded relay still takes a first request, and only a first one.
        s.relay.inner.lock().await.messages = MAX_ALL_MESSAGES;
        for expected in [StatusCode::CREATED, StatusCode::TOO_MANY_REQUESTS] {
            let one = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": sealed});
            assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(one)).await.0, expected);
        }
        s.relay.sweep().await;

        for _ in 1..MAX_OPEN_REQUESTS {
            let ok = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": sealed});
            assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(ok)).await.0, StatusCode::CREATED);
        }
        let ok = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": sealed});
        assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(ok)).await.0, StatusCode::TOO_MANY_REQUESTS);

        // Either side can unpair; afterwards both sides are told so (410), with
        // the proof the unpairing side left.
        let proof = seal_unpair(day, Side::Agent).unwrap();
        let bye = serde_json::json!({ "proof": proof });
        assert_eq!(call(&s.app, "POST", &format!("/v1/channels/{}/revoke", s.c), Some(&day.agent_token), Some(bye)).await.0, StatusCode::NO_CONTENT);
        let (st, body) = call(&s.app, "GET", &req_path, Some(&day.phone_token), None).await;
        assert_eq!(st, StatusCode::GONE);
        assert!(verify_unpair(day, Side::Agent, &serde_json::from_value::<Revoked>(body).unwrap().proof.unwrap()));
        let ok = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": sealed});
        assert_eq!(call(&s.app, "POST", &req_path, Some(&day.agent_token), Some(ok)).await.0, StatusCode::GONE);
    }

    #[tokio::test]
    async fn push_is_content_free_signed_and_drops_dead_tokens() {
        use ring::signature::{EcdsaKeyPair, KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING};
        use std::sync::Mutex as StdMutex;

        // Mock APNs: records each push, answers 200 then 410.
        #[derive(Clone, Default)]
        struct Seen(Arc<StdMutex<Vec<(String, HeaderMap, String)>>>);
        let seen = Seen::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mock = {
            let seen = seen.clone();
            let calls = calls.clone();
            Router::new().route(
                "/3/device/{token}",
                post(move |Path(token): Path<String>, headers: HeaderMap, body: String| {
                    let seen = seen.clone();
                    let calls = calls.clone();
                    async move {
                        seen.0.lock().unwrap().push((token, headers, body));
                        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            StatusCode::OK
                        } else {
                            StatusCode::GONE
                        }
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let public = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap()
            .public_key()
            .as_ref()
            .to_vec();
        use base64::Engine as _;
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref())
        );
        let apns = push::Apns::new(&pem, "KEYID12345", "TEAMID1234", "dev.atmospherelabs.zipher", Some(mock_url)).unwrap();

        let s = paired_setup_on(Relay::new(None).with_apns(apns)).await;
        let (relay, app, c, day) = (s.relay.clone(), s.app.clone(), s.c.clone(), &s.day);

        let push_path = format!("/v1/channels/{c}/push");
        let token = "a".repeat(64);
        let target = serde_json::json!({"platform": "apns", "token": token, "sandbox": true});
        assert_eq!(call(&app, "POST", &push_path, Some(&day.agent_token), Some(target.clone())).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&app, "POST", &push_path, Some(&day.phone_token), Some(serde_json::json!({"platform": "apns", "token": "zz"}))).await.0, StatusCode::BAD_REQUEST);

        let send = |amount: u64| {
            let mut req = request_for(now_unix());
            (req.amount, req.address, req.memo) = (amount, "u1secretaddress".into(), Some("secret memo".into()));
            let sealed = seal_request(day, &req).unwrap();
            serde_json::json!({"approval_id": req.approval_id, "expires_at": req.expires_at, "sealed": sealed, "wake": target})
        };
        let req_path = format!("/v1/channels/{c}/requests");
        call(&app, "POST", &req_path, Some(&day.agent_token), Some(send(123_456_789))).await;
        for _ in 0..50 {
            if !seen.0.lock().unwrap().is_empty() { break }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        {
            let got = seen.0.lock().unwrap();
            assert_eq!(got.len(), 1);
            let (tok, headers, body) = &got[0];
            assert_eq!(tok, &token);
            assert_eq!(headers["apns-topic"], "dev.atmospherelabs.zipher");
            assert_eq!(headers["apns-push-type"], "alert");
            // Nothing about the payment reaches Apple.
            for secret in ["123456789", "1.23456789", "u1secretaddress", "secret memo"] {
                assert!(!body.contains(secret), "push leaked {secret}");
            }
            // The provider token verifies with the key's public half.
            let jwt = headers["authorization"].to_str().unwrap().strip_prefix("bearer ").unwrap();
            let (input, sig) = jwt.rsplit_once('.').unwrap();
            let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig).unwrap();
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public).verify(input.as_bytes(), &sig).unwrap();
        }

        // The target came with the request and was not kept, and the phone never
        // sees it either.
        assert!(relay.inner.lock().await.channels.values().all(|ch| ch.stored.push.is_none()));
        let (_, list) = call(&app, "GET", &req_path, Some(&day.phone_token), None).await;
        assert!(!list.to_string().contains(&token));

        // A burst of requests wakes the phone once.
        call(&app, "POST", &req_path, Some(&day.agent_token), Some(send(2))).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(seen.0.lock().unwrap().len(), 1);

        // v1 stored the target. After the interval the next push gets 410 Gone
        // and the relay forgets it.
        assert_eq!(call(&app, "POST", &push_path, Some(&day.phone_token), Some(target.clone())).await.0, StatusCode::NO_CONTENT);
        for ch in relay.inner.lock().await.channels.values_mut() {
            ch.last_push = None;
        }
        call(&app, "POST", &req_path, Some(&day.agent_token), Some(send(1))).await;
        for _ in 0..50 {
            let gone = relay.inner.lock().await.channels.values().all(|ch| ch.stored.push.is_none());
            if gone { break }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(relay.inner.lock().await.channels.values().all(|ch| ch.stored.push.is_none()));
    }

    #[tokio::test]
    async fn registrations_cost_work_and_unused_ones_expire() {
        let relay = Relay::new(None);
        let app = relay.clone().router();
        let day = DayChain::new(20_416, [3u8; 32]).day(20_416).unwrap();
        let c = b64(&day.channel_id);
        let mut reg = serde_json::json!({
            "channel_id": c,
            "agent_token_hash": b64(&token_hash(&day.agent_token)),
            "phone_token_hash": b64(&token_hash(&day.phone_token)),
            "rotated": true,
        });
        reg["pow"] = 0.into();
        let pow = solve_pow(&day.channel_id, REGISTER_POW_BITS);
        if pow != 0 {
            assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg.clone())).await.0, StatusCode::FORBIDDEN);
        }
        reg["pow"] = pow.into();
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg)).await.0, StatusCode::CREATED);

        // Never used: swept once UNUSED_TTL has passed.
        relay.inner.lock().await.channels.get_mut(&day.channel_id).unwrap().created -= UNUSED_TTL + Duration::from_secs(1);
        relay.sweep().await;
        assert!(relay.inner.lock().await.channels.is_empty());

        // Requests must live long enough to be seen.
        let s = paired_setup().await;
        let day = &s.day;
        let now = now_unix();
        let sealed = Sealed { nonce: b64(&[0u8; 24]), ciphertext: "A".repeat(10) };
        let post = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 5, "sealed": sealed});
        let path = format!("/v1/channels/{}/requests", s.c);
        assert_eq!(call(&s.app, "POST", &path, Some(&day.agent_token), Some(post)).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rotated_day_mailboxes_work_without_a_pairing_step() {
        let app = Relay::new(None).router();
        let day = DayChain::new(20_416, [7u8; 32]).day(20_416).unwrap();
        let c = b64(&day.channel_id);
        let reg = serde_json::json!({
            "channel_id": c,
            "agent_token_hash": b64(&token_hash(&day.agent_token)),
            "phone_token_hash": b64(&token_hash(&day.phone_token)),
            "rotated": true,
        });
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg.clone())).await.0, StatusCode::CREATED);
        // The other side registering the same day is harmless.
        assert_eq!(call(&app, "POST", "/v1/channels", None, Some(reg)).await.0, StatusCode::CONFLICT);
        let (st, list) = call(&app, "GET", &format!("/v1/channels/{c}/requests"), Some(&day.phone_token), None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(list["requests"].as_array().unwrap().is_empty());
        let now = now_unix();
        let sealed = Sealed { nonce: b64(&[0u8; 24]), ciphertext: "A".repeat(10) };
        let post = serde_json::json!({"approval_id": new_approval_id(), "expires_at": now + 60, "sealed": sealed});
        assert_eq!(call(&app, "POST", &format!("/v1/channels/{c}/requests"), Some(&day.agent_token), Some(post)).await.0, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn paired_channels_survive_restart_but_messages_do_not() {
        let dir = std::env::temp_dir().join(format!("zipher-relay-test-{}", new_approval_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("channels.json");
        let s = paired_setup_on(Relay::new(Some(file.clone()))).await;
        s.relay.flush().await.unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains(&b64(s.day.agent_token.as_ref())) && !saved.contains(&b64(s.day.phone_token.as_ref())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let restarted = Relay::new(Some(file));
        assert_eq!(restarted.load().await.unwrap(), 1, "today's mailbox, not the finished pairing");
        let app2 = restarted.router();
        let (st, list) = call(&app2, "GET", &format!("/v1/channels/{}/requests", s.c), Some(&s.day.phone_token), None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(list["requests"].as_array().unwrap().is_empty());
        // A failed save is reported and tried again.
        let broken = Relay::new(Some(dir.join("missing").join("channels.json")));
        broken.inner.lock().await.dirty = true;
        assert!(broken.flush().await.is_err());
        assert!(broken.inner.lock().await.dirty);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
