//! Mobile HITL (human-in-the-loop) approvals over the blind relay.
//!
//! Protocol v2, see `docs/hitl-relay-protocol.md`.
//! - The relay carries only fixed-size ciphertexts.
//! - Mailbox, tokens and encryption keys change every UTC day and old ones are
//!   erased. Each mailbox is reached over its own Tor circuits by default, so
//!   the relay cannot link days or learn network addresses.
//! - An agent signs a send only after it has verified the paired phone's
//!   Ed25519 signature over the proposal hash it computed itself.
//!
//! Agent state lives in `<data_dir>/hitl.json` with mode 0600. It can read and
//! post requests but cannot approve anything: that needs the phone's signing
//! key. State that cannot be read is an error, never "no phone is paired".

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};
use zipher_hitl_protocol::{self as proto, b64, epoch_of, unb64, wire, DayChain, DayKeys, Side};

use crate::hitl_net::{Net, Reply};

pub use proto::{is_public_address, ApprovalRequest, Purchase};

pub const DEFAULT_RELAY_URL: &str = "https://relay.atmospherelabs.dev";
/// How long the phone has to approve a send.
pub const APPROVAL_TTL_SECS: u64 = 300;
/// How long a pairing code stays valid (the relay drops it after 10 minutes).
pub const PAIRING_TTL_SECS: u64 = 600;
/// Unpairing closes this many upcoming daily mailboxes, so the other side
/// finds out whenever it next looks.
const DAYS_AHEAD: u64 = 7;

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// How to reach a relay. Tor keeps its state under `state_dir`.
struct Route<'a> {
    relay_url: &'a str,
    tor: bool,
    state_dir: &'a Path,
}

/// One day's mailbox, seen from one side.
struct Mailbox<'a> {
    relay_url: &'a str,
    day: DayKeys,
    side: Side,
    net: Net,
}

impl<'a> Route<'a> {
    async fn open(&self, day: DayKeys, side: Side) -> Result<Mailbox<'a>> {
        let net = Net::for_mailbox(self.relay_url, self.tor, self.state_dir, &day.channel_id).await?;
        Ok(Mailbox { relay_url: self.relay_url, day, side, net })
    }
}

impl Mailbox<'_> {
    fn url(&self, rest: &str) -> String {
        format!("{}/v1/channels/{}{rest}", self.relay_url, b64(&self.day.channel_id))
    }

    fn token(&self) -> &[u8; 32] {
        match self.side {
            Side::Agent => &self.day.agent_token,
            Side::Phone => &self.day.phone_token,
        }
    }

    /// Make sure this day's mailbox exists. Either side may create it.
    async fn create(&self) -> Result<()> {
        register(&self.net, self.relay_url, &self.day.channel_id, &self.day.agent_token, &self.day.phone_token, true).await
    }

    async fn get(&self, rest: &str) -> Result<Reply> {
        self.net.get(&self.url(rest), Some(self.token())).await
    }

    /// Post, creating the mailbox if nobody has used it today. Safe to repeat.
    async fn post(&self, rest: &str, body: Vec<u8>) -> Result<Reply> {
        let url = self.url(rest);
        let r = self.net.post_again(&url, self.token(), body.clone()).await?;
        if r.status != 404 {
            return Ok(r);
        }
        self.create().await?;
        self.net.post_again(&url, self.token(), body).await
    }

    async fn revoke(&self) -> Result<()> {
        let proof = Some(proto::seal_unpair(&self.day, self.side)?);
        self.post("/revoke", serde_json::to_vec(&wire::Revoked { proof })?).await?;
        Ok(())
    }

    fn peer_left(&self, reply: &Reply) -> bool {
        let peer = if self.side == Side::Agent { Side::Phone } else { Side::Agent };
        let proof = reply.json::<wire::Revoked>().ok().and_then(|r| r.proof);
        proof.is_some_and(|p| proto::verify_unpair(&self.day, peer, &p))
    }

    /// The relay says the mailbox was closed. Whether the other side did it is
    /// proven by the note it left, not by the relay's word.
    fn closed(&self, reply: &Reply) -> anyhow::Error {
        match (self.side, self.peer_left(reply)) {
            (Side::Agent, true) => anyhow!(PHONE_LEFT),
            (Side::Phone, true) => anyhow!(UNPAIRED),
            _ => anyhow!("The relay closed this connection without proof that the other side unpaired. Pair again if this keeps happening."),
        }
    }
}

/// The phone app looks for this exact text to clear its pairing.
const UNPAIRED: &str = "This agent was unpaired.";
const PHONE_LEFT: &str = "The phone unpaired this agent. Run `zipher pair` to pair again, or `zipher unpair` to go without a phone.";

/// Create a mailbox, doing as much work as the relay asks for.
async fn register(
    net: &Net,
    relay: &str,
    channel_id: &proto::ChannelId,
    agent_token: &[u8; 32],
    phone_token: &[u8; 32],
    daily: bool,
) -> Result<()> {
    let mut bits = proto::REGISTER_POW_BITS;
    for _ in 0..4 {
        let id = *channel_id;
        let pow = tokio::task::spawn_blocking(move || proto::solve_pow(&id, bits)).await.context("proof of work")?;
        let body = serde_json::to_vec(&wire::RegisterChannel {
            channel_id: b64(channel_id),
            agent_token_hash: b64(&proto::token_hash(agent_token)),
            phone_token_hash: b64(&proto::token_hash(phone_token)),
            rotated: daily,
            pow,
        })?;
        let r = net.post(&format!("{relay}/v1/channels"), None, Some(body)).await?;
        match r.status {
            201 => return Ok(()),
            409 if daily => return Ok(()),
            403 => match r.json::<wire::WorkNeeded>() {
                Ok(w) if w.pow_bits > bits && w.pow_bits <= proto::MAX_POW_BITS => bits = w.pow_bits,
                _ => bail!("Relay refused the mailbox (403)"),
            },
            429 => bail!("The relay is busy. Try again in a few minutes."),
            s => bail!("Relay refused the mailbox ({s})"),
        }
    }
    bail!("The relay is busy. Try again in a few minutes.")
}

/// Close today's and the coming week's mailboxes with proof of who did it.
async fn revoke_days(route: &Route<'_>, chain: &DayChain, side: Side) -> Result<()> {
    let today = epoch_of(now_unix());
    let days = (today..=today + DAYS_AHEAD).map(|e| async move { route.open(chain.day(e)?, side).await?.revoke().await });
    futures_util::future::join_all(days).await.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Agent state
// ---------------------------------------------------------------------------

const STATE_VERSION: u32 = 2;

#[derive(Clone, Serialize, Deserialize)]
struct Pairing {
    relay_url: String,
    agent_name: String,
    agent_public: String,
    phone_signing: String,
    /// The first day `chain_key` opens; see [`DayChain`].
    epoch: u64,
    chain_key: String,
    paired_at: u64,
    tor: bool,
    /// Where the phone asked to be woken, if it did.
    #[serde(default)]
    wake: Option<wire::WakeTarget>,
    /// The phone unpaired, with proof. Kept until the operator pairs or unpairs,
    /// so payments stay blocked instead of falling back to needing no phone.
    #[serde(default)]
    closed: bool,
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.chain_key.zeroize();
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AgentState {
    version: u32,
    pairing: Option<Pairing>,
}

fn state_path(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("hitl.json")
}

const PAIR_AGAIN: &str = "Run `zipher pair` in a terminal to pair your phone again, or `zipher unpair` to go without one.";

fn load_state(data_dir: &str) -> Result<Option<Pairing>> {
    let bytes = match std::fs::read(state_path(data_dir)) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("read hitl.json"),
    };
    let damaged = || anyhow!("The phone pairing file (hitl.json) is damaged. {PAIR_AGAIN}");
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    match value.get("version").and_then(|v| v.as_u64()) {
        Some(v) if v == STATE_VERSION as u64 => {
            Ok(serde_json::from_value::<AgentState>(value).map_err(|_| damaged())?.pairing)
        }
        Some(_) => bail!("The phone pairing was made by a newer version of Zipher. Update it, or pair again."),
        // Version 1 had no number.
        None if value.is_object() && value.get("pairing").is_none_or(|p| p.is_null()) => Ok(None),
        None => bail!("Phone approvals were upgraded and the earlier pairing no longer works. {PAIR_AGAIN}"),
    }
}

fn save_state(data_dir: &str, pairing: Option<Pairing>) -> Result<()> {
    let json = Zeroizing::new(serde_json::to_vec_pretty(&AgentState { version: STATE_VERSION, pairing })?);
    crate::private_file::replace(&state_path(data_dir), &json).context("write hitl.json")
}

/// Held while state is read and written, so two agents on the same wallet
/// cannot undo each other's changes.
fn lock_state(data_dir: &str) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(Path::new(data_dir).join("hitl.lock")).context("open hitl.lock")?;
    file.lock().context("lock hitl.lock")?;
    Ok(file)
}

struct Paired {
    relay_url: String,
    tor: bool,
    chain: DayChain,
    agent_public: [u8; 32],
    phone_signing: [u8; 32],
    wake: Option<wire::WakeTarget>,
}

impl Pairing {
    fn chain(&self) -> Result<DayChain> {
        Ok(DayChain::new(self.epoch, unb64(&self.chain_key)?))
    }

    fn open(&self) -> Result<Paired> {
        Ok(Paired {
            relay_url: self.relay_url.clone(),
            tor: self.tor,
            chain: self.chain()?,
            agent_public: unb64(&self.agent_public)?,
            phone_signing: unb64(&self.phone_signing)?,
            wake: self.wake.clone(),
        })
    }
}

impl Paired {
    fn route<'a>(&'a self, data_dir: &'a str) -> Route<'a> {
        Route { relay_url: &self.relay_url, tor: self.tor, state_dir: Path::new(data_dir) }
    }

    async fn mailbox<'a>(&'a self, data_dir: &'a str, created_at: u64) -> Result<Mailbox<'a>> {
        self.route(data_dir).open(self.chain.day(epoch_of(created_at))?, Side::Agent).await
    }
}

/// The current pairing, after erasing the keys of days that are over.
fn paired(data_dir: &str) -> Result<Paired> {
    let _lock = lock_state(data_dir)?;
    let mut pairing = load_state(data_dir)?.ok_or_else(|| anyhow!("No phone is paired. Run `zipher pair` first."))?;
    if pairing.closed {
        bail!(PHONE_LEFT);
    }
    let mut chain = pairing.chain()?;
    if chain.advance_to(proto::oldest_open_epoch(now_unix()))? {
        pairing.epoch = chain.epoch();
        pairing.chain_key.zeroize();
        pairing.chain_key = b64(chain.key());
        save_state(data_dir, Some(pairing.clone()))?;
    }
    pairing.open()
}

/// Change the saved pairing `p`, unless the phone was paired anew meanwhile.
fn update(data_dir: &str, p: &Paired, change: impl FnOnce(&mut Pairing)) -> Result<()> {
    let _lock = lock_state(data_dir)?;
    if let Some(mut pairing) = load_state(data_dir)?.filter(|now| now.phone_signing == b64(&p.phone_signing)) {
        change(&mut pairing);
        save_state(data_dir, Some(pairing))?;
    }
    Ok(())
}

/// Remember where to wake the phone.
fn remember_wake(data_dir: &str, p: &Paired, wake: &Option<wire::WakeTarget>) -> Result<()> {
    if p.wake == *wake {
        return Ok(());
    }
    update(data_dir, p, |pairing| pairing.wake = wake.clone())
}

/// The relay says the mailbox is closed: remember it if the phone did that.
fn agent_closed(data_dir: &str, p: &Paired, mailbox: &Mailbox<'_>, reply: &Reply) -> anyhow::Error {
    if mailbox.peer_left(reply) {
        if let Err(e) = update(data_dir, p, |pairing| pairing.closed = true) {
            return e;
        }
    }
    mailbox.closed(reply)
}

/// Public summary of the agent's pairing state. Contains no secrets.
#[derive(Debug, Clone, Serialize)]
pub struct HitlStatus {
    pub paired: bool,
    pub relay_url: Option<String>,
    pub agent_name: Option<String>,
    pub paired_at: Option<u64>,
    pub tor: Option<bool>,
}

pub fn status(data_dir: &str) -> Result<HitlStatus> {
    let p = load_state(data_dir)?;
    Ok(HitlStatus {
        paired: p.is_some(),
        relay_url: p.as_ref().map(|p| p.relay_url.clone()),
        agent_name: p.as_ref().map(|p| p.agent_name.clone()),
        paired_at: p.as_ref().map(|p| p.paired_at),
        tor: p.as_ref().map(|p| p.tor),
    })
}

/// Fails when the pairing cannot be read, so nobody mistakes that for having
/// no phone to ask.
pub fn is_paired(data_dir: &str) -> Result<bool> {
    Ok(load_state(data_dir)?.is_some())
}

/// Whether the paired phone ended the pairing. Nothing may be paid until the
/// operator decides how to go on.
pub fn phone_left(data_dir: &str) -> Result<bool> {
    Ok(load_state(data_dir)?.is_some_and(|p| p.closed))
}

/// Names the current pairing. An approval counts only while the phone that
/// gave it is still the paired one.
pub fn pairing_id(data_dir: &str) -> Result<Option<String>> {
    Ok(load_state(data_dir)?.filter(|p| !p.closed).map(|p| p.phone_signing.clone()))
}

// ---------------------------------------------------------------------------
// Agent: pairing
// ---------------------------------------------------------------------------

/// What the operator shows to the phone. `uri` contains the pairing secret:
/// display it locally as a QR code, never send it anywhere else.
#[derive(Clone, Serialize)]
pub struct PairingStart {
    pub uri: String,
    pub check_code: String,
    pub relay_url: String,
    pub expires_in_secs: u64,
    pub tor: bool,
}

enum Step {
    /// No phone yet.
    Commit,
    /// A phone committed to its keys and we answered with our nonce.
    Reveal(proto::AgentPairing),
    /// Both screens show the code.
    Compare(Box<proto::Paired>),
    Done,
}

/// An unfinished pairing. It holds the pairing secret in memory only and is
/// meant for the operator's own terminal (`zipher pair`). Never expose it to
/// an agent: whoever holds the secret could pair a fake phone.
pub struct PairingSession {
    offer: proto::PairingOffer,
    agent: proto::AgentSecret,
    tokens: proto::ChannelTokens,
    net: Net,
    tor: bool,
    started: std::time::Instant,
    step: tokio::sync::Mutex<Step>,
    pub start: PairingStart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingProgress {
    /// Waiting for the phone to scan and answer.
    Waiting,
    /// A phone answered. Have the operator type the code their phone shows and
    /// pass it to [`PairingSession::confirm`], or call
    /// [`PairingSession::reject`]. Nothing is saved until then: if someone else
    /// scanned the pairing code first, their phone, not the owner's, would be
    /// the one answering. The code is not given out here, so nobody can
    /// confirm it by habit without looking at the phone.
    Confirm,
    /// The pairing code expired; start again.
    Expired,
}

fn pair_url(offer: &proto::PairingOffer, stage: &str) -> String {
    format!("{}/v1/channels/{}/pair/{stage}", offer.relay_url, b64(&offer.channel_id))
}

fn pair_step<T: Serialize>(message: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&wire::PairStep { body: serde_json::to_string(message)? })?)
}

fn read_step<T: serde::de::DeserializeOwned>(reply: &Reply) -> Result<T> {
    serde_json::from_str(&reply.json::<wire::PairStep>()?.body).context("unexpected pairing message")
}

/// Register a pairing channel with the relay and return the session to poll.
/// An existing pairing stays active until the new one completes.
pub async fn start_pairing(
    data_dir: &str,
    relay_url: Option<&str>,
    agent_name: &str,
    tor: bool,
) -> Result<PairingSession> {
    let agent = proto::AgentSecret::generate();
    let offer = proto::PairingOffer::new(relay_url.unwrap_or(DEFAULT_RELAY_URL), agent_name, &agent)?;
    let tokens = offer.tokens();
    let net = Net::for_mailbox(&offer.relay_url, tor, Path::new(data_dir), &offer.channel_id).await?;
    register(&net, &offer.relay_url, &offer.channel_id, &tokens.agent, &tokens.phone, false).await?;
    let start = PairingStart {
        uri: offer.to_uri(),
        check_code: offer.check_code(),
        relay_url: offer.relay_url.clone(),
        expires_in_secs: PAIRING_TTL_SECS,
        tor: net.is_tor(),
    };
    Ok(PairingSession {
        offer,
        agent,
        tokens,
        net,
        tor,
        started: std::time::Instant::now(),
        step: tokio::sync::Mutex::new(Step::Commit),
        start,
    })
}

impl PairingSession {
    /// Move the pairing along as far as the phone's messages allow.
    pub async fn poll(&self) -> Result<PairingProgress> {
        let mut step = self.step.lock().await;
        loop {
            let stage = match &*step {
                Step::Compare(_) => return Ok(PairingProgress::Confirm),
                Step::Done => bail!("This pairing is finished. Run `zipher pair` again."),
                Step::Commit => "commit",
                Step::Reveal(_) => "reveal",
            };
            if self.started.elapsed() >= Duration::from_secs(PAIRING_TTL_SECS) {
                return Ok(PairingProgress::Expired);
            }
            let r = self.net.get(&pair_url(&self.offer, stage), Some(&self.tokens.agent)).await?;
            match r.status {
                200 => {}
                204 => return Ok(PairingProgress::Waiting),
                404 => return Ok(PairingProgress::Expired),
                s => bail!("Relay returned {s}"),
            }
            *step = match &*step {
                Step::Reveal(pairing) => {
                    Step::Compare(Box::new(pairing.finish(&self.offer, &self.agent, &read_step(&r)?)?))
                }
                _ => {
                    let (pairing, nonce) = proto::AgentPairing::answer(&self.offer, &read_step(&r)?, now_unix())?;
                    self.send("nonce", &nonce).await?;
                    Step::Reveal(pairing)
                }
            };
        }
    }

    async fn send<T: Serialize>(&self, stage: &str, message: &T) -> Result<()> {
        let r = self.net.post_again(&pair_url(&self.offer, stage), &self.tokens.agent, pair_step(message)?).await?;
        match r.status {
            201 => Ok(()),
            404 => bail!("The pairing code expired. Run `zipher pair` again."),
            s => bail!("Relay returned {s}"),
        }
    }

    /// Whether `typed`, read by the operator from their own phone, is the code
    /// of the phone that answered. Spaces are ignored.
    pub async fn code_matches(&self, typed: &str) -> bool {
        let digits: String = typed.chars().filter(|c| !c.is_whitespace()).collect();
        matches!(&*self.step.lock().await, Step::Compare(p) if p.code == digits)
    }

    /// The operator typed the code their phone shows: save the pairing and
    /// tell the phone.
    pub async fn confirm(&self, data_dir: &str, typed: &str) -> Result<()> {
        if !self.code_matches(typed).await {
            bail!("That is not the code of the phone that answered.");
        }
        let mut step = self.step.lock().await;
        let Step::Compare(p) = &*step else { bail!("No phone has answered yet.") };
        // The relay drops the pairing messages at this age, so the phone could
        // no longer learn the answer.
        if self.started.elapsed() >= Duration::from_secs(PAIRING_TTL_SECS) {
            bail!("The pairing code expired. Run `zipher pair` again.");
        }
        let new = Pairing {
            relay_url: self.offer.relay_url.clone(),
            agent_name: self.offer.agent_name.clone(),
            agent_public: b64(&p.agent_public),
            phone_signing: b64(&p.phone_signing),
            epoch: p.chain.epoch(),
            chain_key: b64(p.chain.key()),
            paired_at: now_unix(),
            tor: self.tor,
            wake: None,
            closed: false,
        };
        let old = {
            let _lock = lock_state(data_dir)?;
            let old = load_state(data_dir).ok().flatten();
            save_state(data_dir, Some(new))?;
            old
        };
        // From here the phone may have been told, whatever the relay answers.
        // Going back could leave the owner's phone saying "paired" while the
        // agent pays without asking it, so the new pairing stays.
        let told = self.send("result", &p.result(true)).await;
        *step = Step::Done;
        drop(step);
        if let Some(Ok(old)) = old.map(|p| p.open()) {
            let _ = revoke_days(&old.route(data_dir), &old.chain, Side::Agent).await;
        }
        told.context("The relay failed at the last step. If your phone says it is paired, you are done. If not, run `zipher pair` again; until then payments that need approval stay blocked")?;
        tracing::info!("[HITL] Paired with phone");
        Ok(())
    }

    /// The codes differ: someone else's phone answered. Tell it so, and keep
    /// any existing pairing.
    pub async fn reject(&self) -> Result<()> {
        let mut step = self.step.lock().await;
        if let Step::Compare(p) = &*step {
            let refusal = p.result(false);
            *step = Step::Done;
            self.send("result", &refusal).await?;
        }
        Ok(())
    }
}

/// Forget the phone and close the mailboxes. Works even when the saved
/// pairing cannot be read.
pub async fn unpair(data_dir: &str) -> Result<()> {
    let old = {
        let _lock = lock_state(data_dir)?;
        let old = load_state(data_dir).ok().flatten();
        save_state(data_dir, None)?;
        old
    };
    if let Some(Ok(p)) = old.map(|p| p.open()) {
        let _ = revoke_days(&p.route(data_dir), &p.chain, Side::Agent).await;
    }
    Ok(())
}

/// Right after pairing, wait for the phone to say how to wake it. Returns
/// whether it did.
pub async fn await_wake_target(data_dir: &str, up_to: Duration) -> Result<bool> {
    let p = paired(data_dir)?;
    let mailbox = p.mailbox(data_dir, now_unix()).await?;
    let until = std::time::Instant::now() + up_to;
    loop {
        if let Some(wake) = read_wake(&mailbox).await? {
            remember_wake(data_dir, &p, &wake)?;
            return Ok(wake.is_some());
        }
        if std::time::Instant::now() >= until {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The phone's note for today: absent, "don't wake me", or where to.
async fn read_wake(mailbox: &Mailbox<'_>) -> Result<Option<Option<wire::WakeTarget>>> {
    let r = mailbox.get("/wake").await?;
    match r.status {
        200 => Ok(proto::open_wake(&mailbox.day, &r.json()?).ok()),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Agent: approvals
// ---------------------------------------------------------------------------

/// Everything the phone is asked to approve.
pub struct ApprovalInput<'a> {
    pub network: &'a str,
    pub address: &'a str,
    pub amount: u64,
    pub fee: u64,
    pub memo: Option<&'a str>,
    pub context_id: Option<&'a str>,
    pub tool: &'a str,
    pub purchase: Option<Purchase>,
}

/// Shop text made safe to show: hidden characters removed, cut to length.
pub fn shop_text(text: &str, max: usize) -> Option<String> {
    let mut out = String::new();
    for c in text.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if proto::misleading_char(c) || (c == ' ' && (out.is_empty() || out.ends_with(' '))) {
            continue;
        }
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    let out = out.trim_end().to_string();
    (!out.is_empty()).then_some(out)
}

/// Encrypt the send for the paired phone and post it to today's mailbox.
/// Keep the returned request: the decision is only checked against this copy.
pub async fn request_approval(data_dir: &str, input: ApprovalInput<'_>) -> Result<ApprovalRequest> {
    let mut p = paired(data_dir)?;
    let now = now_unix();
    let req = ApprovalRequest {
        approval_id: proto::new_approval_id(),
        network: input.network.to_string(),
        address: input.address.to_string(),
        amount: input.amount,
        fee: input.fee,
        memo: input.memo.map(str::to_string),
        context_id: input.context_id.map(str::to_string),
        tool: input.tool.to_string(),
        purchase: input.purchase,
        created_at: now,
        expires_at: now + APPROVAL_TTL_SECS,
    };
    let wake = {
        let mailbox = p.mailbox(data_dir, now).await?;
        read_wake(&mailbox).await.unwrap_or(None)
    };
    if let Some(wake) = wake {
        remember_wake(data_dir, &p, &wake)?;
        p.wake = wake;
    }
    let mailbox = p.mailbox(data_dir, now).await?;
    let sealed = proto::seal_request(&mailbox.day, &req)?;
    let body = serde_json::to_vec(&wire::PostRequest {
        approval_id: req.approval_id.clone(),
        expires_at: req.expires_at,
        sealed,
        wake: p.wake.clone(),
    })?;
    let r = mailbox.post("/requests", body).await?;
    match r.status {
        // 409: an earlier attempt arrived but its reply was lost. The id is
        // random, so it cannot be anyone else's.
        201 | 409 => {}
        410 => return Err(agent_closed(data_dir, &p, &mailbox, &r)),
        429 => bail!("Too many approval requests are open. Wait for them to expire."),
        400 => bail!("The relay refused the approval request. Check that this computer's date and time are right."),
        s => bail!("Relay refused the approval request ({s})"),
    }
    tracing::info!("[HITL] Approval request sent to paired phone");
    Ok(req)
}

/// The payment was replaced or finished: take the request off the phone.
pub async fn cancel_approval(data_dir: &str, req: &ApprovalRequest) -> Result<()> {
    let p = paired(data_dir)?;
    let mailbox = p.mailbox(data_dir, req.created_at).await?;
    mailbox.net.post(&mailbox.url(&format!("/requests/{}/cancel", req.approval_id)), Some(mailbox.token()), None).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    Pending,
    Approved,
    Rejected,
    /// An answer arrived that the paired phone did not sign for this payment.
    Invalid,
    Expired,
}

/// Fetch and verify the phone's decision for a request this agent sent. The
/// relay keeps the decision until it expires, so the caller must use an
/// approval only once.
pub async fn check_approval(data_dir: &str, req: &ApprovalRequest) -> Result<ApprovalOutcome> {
    if now_unix() > req.expires_at {
        return Ok(ApprovalOutcome::Expired);
    }
    let p = paired(data_dir).context("Cannot check the approval")?;
    let mailbox = p.mailbox(data_dir, req.created_at).await?;
    let r = mailbox.get(&format!("/decisions/{}", req.approval_id)).await?;
    match r.status {
        200 => {}
        204 => return Ok(ApprovalOutcome::Pending),
        404 => return Ok(ApprovalOutcome::Expired),
        410 => return Err(agent_closed(data_dir, &p, &mailbox, &r)),
        s => bail!("Relay returned {s}"),
    }
    let decision = r
        .json()
        .and_then(|sealed| proto::open_decision(&mailbox.day, &req.approval_id, &sealed))
        .and_then(|d| proto::verify_decision(&p.agent_public, &p.phone_signing, req, &d, now_unix()));
    Ok(match decision {
        Ok(true) => ApprovalOutcome::Approved,
        Ok(false) => ApprovalOutcome::Rejected,
        Err(e) => {
            tracing::warn!("[HITL] Discarded an invalid decision: {e}");
            ApprovalOutcome::Invalid
        }
    })
}

// ---------------------------------------------------------------------------
// Phone side (called from the app through flutter_rust_bridge)
// ---------------------------------------------------------------------------

/// What the phone shows before the user confirms pairing.
#[derive(Debug, Clone, Serialize)]
pub struct PairingPreview {
    pub relay_host: String,
    pub default_relay: bool,
    pub agent_name: String,
    pub check_code: String,
}

pub fn phone_preview_pairing(uri: &str) -> Result<PairingPreview> {
    let offer = proto::PairingOffer::from_uri(uri)?;
    Ok(PairingPreview {
        relay_host: proto::relay_host(&offer.relay_url)?.to_string(),
        default_relay: offer.relay_url == DEFAULT_RELAY_URL,
        agent_name: offer.agent_name.clone(),
        check_code: offer.check_code(),
    })
}

/// The phone's record of a pairing, signing key included. Keep the whole JSON
/// in platform secure storage.
#[derive(Clone, Serialize, Deserialize)]
pub struct PhonePairing {
    pub version: u32,
    pub relay_url: String,
    pub agent_name: String,
    agent_public: String,
    signing_key: String,
    epoch: u64,
    chain_key: String,
}

impl Drop for PhonePairing {
    fn drop(&mut self) {
        self.signing_key.zeroize();
        self.chain_key.zeroize();
    }
}

impl PhonePairing {
    pub fn from_json(json: &str) -> Result<Self> {
        let p: Self = serde_json::from_str(json).map_err(|_| anyhow!("Pair your agent again: this pairing cannot be read."))?;
        anyhow::ensure!(p.version == STATE_VERSION, "Pair your agent again: this pairing is from another version.");
        Ok(p)
    }
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }
    pub fn relay_host(&self) -> Result<&str> {
        proto::relay_host(&self.relay_url)
    }
    fn chain(&self) -> Result<DayChain> {
        Ok(DayChain::new(self.epoch, unb64(&self.chain_key)?))
    }
    fn signer(&self) -> Result<proto::PhoneSigner> {
        Ok(proto::PhoneSigner::from_bytes(&*Zeroizing::new(unb64(&self.signing_key)?)))
    }

    /// Erase the keys of days that are over. Returns whether to save again.
    pub fn erase_old_keys(&mut self) -> Result<bool> {
        let mut chain = self.chain()?;
        let changed = chain.advance_to(proto::oldest_open_epoch(now_unix()))?;
        if changed {
            self.epoch = chain.epoch();
            self.chain_key.zeroize();
            self.chain_key = b64(chain.key());
        }
        Ok(changed)
    }

    async fn mailbox<'a>(&'a self, route: &PhoneRoute<'a>, epoch: u64) -> Result<Mailbox<'a>> {
        route.to(&self.relay_url).open(self.chain()?.day(epoch)?, Side::Phone).await
    }
}

/// How the phone reaches the relay.
pub struct PhoneRoute<'a> {
    /// App documents directory; Tor keeps its state under it.
    pub state_dir: &'a str,
    pub use_tor: bool,
}

impl<'a> PhoneRoute<'a> {
    fn to(&self, relay_url: &'a str) -> Route<'a> {
        Route { relay_url, tor: self.use_tor, state_dir: Path::new(self.state_dir) }
    }
}

/// A pairing the computer has not confirmed yet. Contains secrets: keep it in
/// memory only.
#[derive(Clone, Serialize, Deserialize)]
pub struct StagedPairing {
    /// The code both screens must show.
    pub code: String,
    pairing: PhonePairing,
    result_url: String,
    token: String,
    confirm_key: String,
    channel_id: String,
}

/// Answer a pairing offer. The computer replies within seconds, since it is
/// showing the QR code and checking for an answer.
pub async fn phone_begin_pairing(uri: &str, route: &PhoneRoute<'_>) -> Result<StagedPairing> {
    let offer = proto::PairingOffer::from_uri(uri)?;
    let token = offer.tokens().phone;
    let net = Net::for_mailbox(&offer.relay_url, route.use_tor, Path::new(route.state_dir), &offer.channel_id).await?;
    let (phone, commit) = proto::PhonePairing::start(offer.clone());
    let check = |r: &Reply| match r.status {
        200 | 201 | 204 => Ok(()),
        404 => Err(anyhow!("This pairing code has expired. Start pairing again on your computer.")),
        409 => Err(anyhow!("This pairing code was already used. Start pairing again on your computer.")),
        s => Err(anyhow!("Relay returned {s}")),
    };
    check(&net.post_again(&pair_url(&offer, "commit"), &token, pair_step(&commit)?).await?)?;

    let until = std::time::Instant::now() + Duration::from_secs(90);
    let nonce = loop {
        let r = net.get(&pair_url(&offer, "nonce"), Some(&token)).await?;
        check(&r)?;
        if r.status == 200 {
            break read_step(&r)?;
        }
        if std::time::Instant::now() >= until {
            bail!("Your computer did not answer. Check that `zipher pair` is still running, then try again.");
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    };
    let (signer, paired, reveal) = phone.reveal(&nonce, now_unix())?;
    check(&net.post_again(&pair_url(&offer, "reveal"), &token, pair_step(&reveal)?).await?)?;
    Ok(StagedPairing {
        code: paired.code.clone(),
        pairing: PhonePairing {
            version: STATE_VERSION,
            relay_url: offer.relay_url.clone(),
            agent_name: offer.agent_name.clone(),
            agent_public: b64(&paired.agent_public),
            signing_key: b64(signer.to_bytes().as_ref()),
            epoch: paired.chain.epoch(),
            chain_key: b64(paired.chain.key()),
        },
        result_url: pair_url(&offer, "result"),
        token: b64(token.as_ref()),
        confirm_key: b64(paired.confirm_key()),
        channel_id: b64(&offer.channel_id),
    })
}

/// Look once whether the operator confirmed on the computer. `None` while
/// waiting; the pairing is only usable, and only to be saved, once confirmed.
pub async fn phone_finish_pairing(staged: &StagedPairing, route: &PhoneRoute<'_>) -> Result<Option<PhonePairing>> {
    let channel_id = unb64(&staged.channel_id)?;
    let net = Net::for_mailbox(&staged.pairing.relay_url, route.use_tor, Path::new(route.state_dir), &channel_id).await?;
    let r = net.get(&staged.result_url, Some(&unb64(&staged.token)?)).await?;
    match r.status {
        204 => return Ok(None),
        200 => {}
        404 => bail!("The pairing code expired before your computer confirmed. Start pairing again."),
        s => bail!("Relay returned {s}"),
    }
    if !proto::verify_pair_result(&unb64(&staged.confirm_key)?, &read_step(&r)?)? {
        bail!("Your computer refused this phone because the codes did not match. If they did look the same, start pairing again.");
    }
    Ok(Some(staged.pairing.clone()))
}

/// Decrypt the agent's open requests from today's mailbox, and yesterday's
/// just after midnight UTC. Requests that fail to decrypt or validate are
/// skipped.
pub async fn phone_fetch_requests(pairing: &PhonePairing, route: &PhoneRoute<'_>) -> Result<Vec<ApprovalRequest>> {
    let now = now_unix();
    let today = epoch_of(now);
    let mut out = Vec::new();
    let yesterday = Some(proto::oldest_open_epoch(now)).filter(|e| (pairing.epoch..today).contains(e));
    for e in std::iter::once(today).chain(yesterday) {
        let mailbox = pairing.mailbox(route, e).await?;
        let r = mailbox.get("/requests").await?;
        match r.status {
            200 => {}
            404 => {
                if e == today {
                    // The agent has not used today's mailbox yet.
                    mailbox.create().await?;
                }
                continue;
            }
            410 => return Err(mailbox.closed(&r)),
            s => bail!("Relay returned {s}"),
        }
        let list: wire::PendingRequests = r.json()?;
        out.extend(
            list.requests
                .iter()
                .filter_map(|r| proto::open_request(&mailbox.day, &r.approval_id, &r.sealed).ok())
                .filter(|r| r.expires_at + proto::CLOCK_SLACK_SECS >= now && epoch_of(r.created_at) == e),
        );
    }
    Ok(out)
}

/// Sign and send the user's decision on a request returned by
/// [`phone_fetch_requests`].
pub async fn phone_submit_decision(
    pairing: &PhonePairing,
    request: &ApprovalRequest,
    approved: bool,
    route: &PhoneRoute<'_>,
) -> Result<()> {
    request.validate()?;
    let now = now_unix();
    if now > request.expires_at + proto::CLOCK_SLACK_SECS {
        bail!("This request has expired.");
    }
    let mailbox = pairing.mailbox(route, epoch_of(request.created_at)).await?;
    let decision = proto::sign_decision(&pairing.signer()?, &unb64(&pairing.agent_public)?, request, approved, now);
    let sealed = proto::seal_decision(&mailbox.day, &decision)?;
    let url = mailbox.url(&format!("/decisions/{}", request.approval_id));
    let r = mailbox.net.post_again(&url, mailbox.token(), serde_json::to_vec(&sealed)?).await?;
    match r.status {
        201 => Ok(()),
        404 => bail!("This request is no longer open: it expired, or your agent withdrew it."),
        409 => bail!("This request was already answered."),
        410 => Err(mailbox.closed(&r)),
        s => bail!("Relay returned {s}"),
    }
}

/// Tell the agent where to send wake-ups (APNs device token in hex, and
/// whether it is a development build), or `None` for no wake-ups. Goes into
/// today's mailbox only, where the agent picks it up and remembers it.
pub async fn phone_set_wake(pairing: &PhonePairing, route: &PhoneRoute<'_>, token: Option<(&str, bool)>) -> Result<()> {
    let target = token.map(|(token, sandbox)| wire::WakeTarget {
        platform: "apns".into(),
        token: token.to_string(),
        sandbox,
    });
    let mailbox = pairing.mailbox(route, epoch_of(now_unix())).await?;
    let r = mailbox.post("/wake", serde_json::to_vec(&proto::seal_wake(&mailbox.day, &target)?)?).await?;
    match r.status {
        204 => Ok(()),
        410 => Err(mailbox.closed(&r)),
        s => bail!("Relay refused the notification setting ({s})"),
    }
}

/// Unpair from the phone: close today's and the coming week's mailboxes.
pub async fn phone_unpair(pairing: &PhonePairing, route: &PhoneRoute<'_>) -> Result<()> {
    revoke_days(&route.to(&pairing.relay_url), &pairing.chain()?, Side::Phone).await
}

#[cfg(test)]
#[path = "hitl_tests.rs"]
mod tests;
