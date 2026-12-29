//! Zipher HITL relay protocol v2: pairing, end-to-end encrypted approval
//! requests and phone-signed decisions. See `docs/hitl-relay-protocol.md`.
//!
//! The relay only ever sees `channel_id`, token hashes and opaque ciphertexts.
//! An agent signs a transaction only after it has verified a phone signature
//! over a proposal hash that it computed itself.

use anyhow::{anyhow, bail, ensure, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const PROTOCOL: &str = "zipher-hitl-v2";
/// Longest lifetime a request may claim, in seconds.
pub const MAX_REQUEST_TTL_SECS: u64 = 600;
/// How far the phone's clock may differ from the agent's when a decision is
/// checked. The agent's own clock alone decides whether a request expired.
pub const CLOCK_SLACK_SECS: u64 = 600;
pub const MAX_ADDRESS_LEN: usize = 256;
pub const MAX_MEMO_BYTES: usize = 512;
pub const MAX_CONTEXT_LEN: usize = 128;
pub const MAX_TOOL_LEN: usize = 64;
pub const MAX_AGENT_NAME_LEN: usize = 64;
pub const MAX_SHOP_LEN: usize = 96;
pub const MAX_ITEM_LEN: usize = 192;
pub const MAX_INVOICE_LEN: usize = 64;

const PAIR_CHECK_PERSONAL: &[u8; 16] = b"ZipherHitlPairCk";
const PAIRED_PERSONAL: &[u8; 16] = b"ZipherHitlPaird2";
const TRANSCRIPT_PERSONAL: &[u8; 16] = b"ZipherHitlTrans2";
const PROPOSAL_PERSONAL: &[u8; 16] = b"ZipherHitlApprv2";
const POW_DOMAIN: &[u8] = b"zipher-relay-pow-v1";
/// Least work required to register a mailbox (about a million hashes). The
/// relay asks for more while it is busy, up to [`MAX_POW_BITS`].
pub const REGISTER_POW_BITS: u32 = 20;
/// Clients refuse to do more work than this, whatever a relay asks for.
pub const MAX_POW_BITS: u32 = 26;
const DECISION_DOMAIN: &[u8] = b"zipher-hitl-decision-v2";
const PAIR_COMMIT_DOMAIN: &[u8] = b"zipher-hitl-pair-commit-v2";
const PAIR_MAC_DOMAIN: &[u8] = b"zipher-hitl-pair-v2";

pub type ChannelId = [u8; 16];

pub fn b64(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn unb64<const N: usize>(s: &str) -> Result<[u8; N]> {
    let v = B64.decode(s.as_bytes()).map_err(|_| anyhow!("invalid base64"))?;
    v.try_into().map_err(|_| anyhow!("wrong length"))
}

fn random<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut out);
    out
}

/// SHA-256 of a bearer token; the relay stores only this.
pub fn token_hash(token: &[u8; 32]) -> [u8; 32] {
    Sha256::digest(token).into()
}

/// Constant-time comparison of a presented token against a stored hash.
pub fn token_matches(token: &[u8], stored_hash: &[u8; 32]) -> bool {
    let h: [u8; 32] = Sha256::digest(token).into();
    h.ct_eq(stored_hash).into()
}

fn hkdf32(salt: &[u8], ikm: &[u8], info: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, out.as_mut())
        .expect("32 bytes is a valid HKDF-SHA256 length");
    out
}

fn put(st: &mut blake2b_simd::State, bytes: &[u8]) {
    st.update(&(bytes.len() as u32).to_le_bytes());
    st.update(bytes);
}

fn put_opt(st: &mut blake2b_simd::State, v: &Option<String>) {
    match v {
        None => {
            st.update(&[0]);
        }
        Some(s) => {
            st.update(&[1]);
            put(st, s.as_bytes());
        }
    }
}

fn hash32(personal: &[u8; 16]) -> blake2b_simd::State {
    blake2b_simd::Params::new().hash_length(32).personal(personal).to_state()
}

/// Bearer tokens for each side of the pairing mailbox.
pub struct ChannelTokens {
    pub agent: Zeroizing<[u8; 32]>,
    pub phone: Zeroizing<[u8; 32]>,
}

// ---------------------------------------------------------------------------
// Daily keys
// ---------------------------------------------------------------------------

/// Mailboxes, tokens and encryption keys change every UTC day.
pub const EPOCH_SECS: u64 = 86_400;
/// A gap longer than this means a broken clock, not a long absence.
const MAX_EPOCH_JUMP: u64 = 3650;

pub fn epoch_of(unix: u64) -> u64 {
    unix / EPOCH_SECS
}

/// The oldest day that can still hold an open request.
pub fn oldest_open_epoch(now: u64) -> u64 {
    epoch_of(now.saturating_sub(MAX_REQUEST_TTL_SECS + 60))
}

/// The secret both sides keep after pairing. Each day's key is a one-way
/// function of the day before, and old keys are erased, so keys stolen today
/// do not open requests recorded earlier.
#[derive(Clone)]
pub struct DayChain {
    epoch: u64,
    key: Zeroizing<[u8; 32]>,
}

impl DayChain {
    pub fn new(epoch: u64, key: [u8; 32]) -> Self {
        Self { epoch, key: Zeroizing::new(key) }
    }
    /// The first day this chain can still open.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    fn key_at(&self, epoch: u64) -> Result<Zeroizing<[u8; 32]>> {
        ensure!(
            epoch >= self.epoch,
            "This device's clock moved backwards, and keys for that day are already erased. Fix the clock, or pair again."
        );
        ensure!(epoch - self.epoch <= MAX_EPOCH_JUMP, "This device's clock looks wrong. Fix it, or pair again.");
        let mut key = self.key.clone();
        for _ in self.epoch..epoch {
            key = hkdf32(b"zipher-hitl-v2 chain", key.as_ref(), b"next day");
        }
        Ok(key)
    }

    /// Erase the keys of days before `epoch`. Returns whether anything changed
    /// and must be saved.
    pub fn advance_to(&mut self, epoch: u64) -> Result<bool> {
        if epoch <= self.epoch {
            return Ok(false);
        }
        self.key = self.key_at(epoch)?;
        self.epoch = epoch;
        Ok(true)
    }

    pub fn day(&self, epoch: u64) -> Result<DayKeys> {
        let key = self.key_at(epoch)?;
        let derive = |what: &[u8]| hkdf32(b"zipher-hitl-v2 day", key.as_ref(), what);
        let mut channel_id = [0u8; 16];
        channel_id.copy_from_slice(&derive(b"channel")[..16]);
        Ok(DayKeys {
            channel_id,
            agent_token: derive(b"agent-token"),
            phone_token: derive(b"phone-token"),
            to_phone: derive(b"agent->phone"),
            to_agent: derive(b"phone->agent"),
        })
    }
}

/// One day's mailbox and encryption keys.
pub struct DayKeys {
    pub channel_id: ChannelId,
    pub agent_token: Zeroizing<[u8; 32]>,
    pub phone_token: Zeroizing<[u8; 32]>,
    to_phone: Zeroizing<[u8; 32]>,
    to_agent: Zeroizing<[u8; 32]>,
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

/// What the agent shows as a QR code. It contains the pairing secret, so it
/// must only be displayed locally and never sent to the relay. Once pairing
/// has finished it opens nothing.
#[derive(Clone)]
pub struct PairingOffer {
    /// The relay's origin, e.g. `https://relay.example`.
    pub relay_url: String,
    pub channel_id: ChannelId,
    pub agent_public: [u8; 32],
    pub pair_secret: Zeroizing<[u8; 32]>,
    pub agent_name: String,
}

/// The agent's X25519 secret for one pairing. It is dropped once paired.
pub struct AgentSecret(StaticSecret);

impl AgentSecret {
    pub fn generate() -> Self {
        Self(StaticSecret::from(random::<32>()))
    }
    pub fn public(&self) -> [u8; 32] {
        PublicKey::from(&self.0).to_bytes()
    }
}

/// Check a relay origin and return its host: `https://host[:port]`, or plain
/// HTTP to this machine for development. Paths, user names and queries are
/// refused so the host shown to the owner is the host contacted.
pub fn relay_host(url: &str) -> Result<&str> {
    ensure!(url.len() <= 200, "relay URL too long");
    let (rest, tls) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (rest, true),
        (_, Some(rest)) => (rest, false),
        _ => bail!("relay must use https"),
    };
    let (host, port) = if let Some(v6) = rest.strip_prefix("[::1]") {
        ("[::1]", v6.strip_prefix(':').or(if v6.is_empty() { None } else { Some("") }))
    } else {
        match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    };
    if let Some(port) = port {
        ensure!(
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0),
            "invalid relay URL"
        );
    }
    ensure!(
        host == "[::1]"
            || (!host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')),
        "invalid relay URL"
    );
    ensure!(tls || is_loopback_host(host), "relay must use https");
    Ok(host)
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn validate_agent_name(name: &str) -> Result<()> {
    ensure!(!name.trim().is_empty(), "agent name is empty");
    ensure!(name.chars().count() <= MAX_AGENT_NAME_LEN, "agent name too long");
    ensure!(!name.chars().any(misleading_char), "agent name has hidden or control characters");
    Ok(())
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3).ok_or_else(|| anyhow!("bad escape"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| anyhow!("bad escape"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| anyhow!("invalid UTF-8"))
}

impl PairingOffer {
    pub fn new(relay_url: &str, agent_name: &str, agent: &AgentSecret) -> Result<Self> {
        let relay_url = relay_url.trim_end_matches('/');
        relay_host(relay_url)?;
        validate_agent_name(agent_name)?;
        Ok(Self {
            relay_url: relay_url.to_string(),
            channel_id: random(),
            agent_public: agent.public(),
            pair_secret: Zeroizing::new(random()),
            agent_name: agent_name.to_string(),
        })
    }

    pub fn tokens(&self) -> ChannelTokens {
        ChannelTokens {
            agent: hkdf32(&self.channel_id, self.pair_secret.as_ref(), b"zipher-hitl-v2 agent-token"),
            phone: hkdf32(&self.channel_id, self.pair_secret.as_ref(), b"zipher-hitl-v2 phone-token"),
        }
    }

    /// Six-digit code shown by both the agent and the phone before pairing.
    /// It catches scanning the wrong terminal's code by mistake. Only the
    /// second code, [`Paired::code`], protects against an attacker.
    pub fn check_code(&self) -> String {
        six_digits(PAIR_CHECK_PERSONAL, &[&self.channel_id, &self.agent_public])
    }

    pub fn to_uri(&self) -> String {
        format!(
            "zipher://pair?v=2&r={}&c={}&k={}&s={}&n={}",
            pct_encode(&self.relay_url),
            b64(&self.channel_id),
            b64(&self.agent_public),
            b64(self.pair_secret.as_ref()),
            pct_encode(&self.agent_name),
        )
    }

    pub fn from_uri(uri: &str) -> Result<Self> {
        let query = uri
            .strip_prefix("zipher://pair?")
            .ok_or_else(|| anyhow!("not a Zipher pairing link"))?;
        let (mut v, mut r, mut c, mut k, mut s, mut n) = (None, None, None, None, None, None);
        for part in query.split('&') {
            let (key, value) = part.split_once('=').ok_or_else(|| anyhow!("malformed pairing link"))?;
            let slot = match key {
                "v" => &mut v,
                "r" => &mut r,
                "c" => &mut c,
                "k" => &mut k,
                "s" => &mut s,
                "n" => &mut n,
                _ => continue,
            };
            ensure!(slot.is_none(), "duplicate pairing parameter");
            *slot = Some(value.to_string());
        }
        match v.as_deref() {
            Some("2") => {}
            Some("1") => bail!("This code comes from an older Zipher on your computer. Update it, then pair again."),
            _ => bail!("This code needs a newer Zipher. Update the app, then pair again."),
        }
        let relay_url = pct_decode(&r.ok_or_else(|| anyhow!("missing relay"))?)?;
        relay_host(&relay_url)?;
        let agent_name = pct_decode(&n.ok_or_else(|| anyhow!("missing agent name"))?)?;
        validate_agent_name(&agent_name)?;
        Ok(Self {
            relay_url,
            channel_id: unb64(&c.ok_or_else(|| anyhow!("missing channel"))?)?,
            agent_public: unb64(&k.ok_or_else(|| anyhow!("missing agent key"))?)?,
            pair_secret: Zeroizing::new(unb64(&s.ok_or_else(|| anyhow!("missing secret"))?)?),
            agent_name,
        })
    }

    /// Proof that a pairing message comes from someone who saw the QR code.
    /// It keeps strangers out; it does not identify the owner's phone.
    fn mac(&self, step: &[u8], parts: &[&[u8]]) -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.pair_secret.as_ref())
            .expect("HMAC accepts any key length");
        for part in [PAIR_MAC_DOMAIN, step, &self.channel_id, &self.agent_public].into_iter().chain(parts.iter().copied()) {
            mac.update(&(part.len() as u32).to_le_bytes());
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    fn check_mac(&self, step: &[u8], parts: &[&[u8]], got: &str) -> Result<()> {
        let got: [u8; 32] = unb64(got)?;
        ensure!(bool::from(got.ct_eq(&self.mac(step, parts))), "pairing message failed verification");
        Ok(())
    }

    fn commitment(&self, phone: &PhonePublic, nonce: &[u8; 32]) -> [u8; 32] {
        Sha256::new()
            .chain_update(PAIR_COMMIT_DOMAIN)
            .chain_update(self.channel_id)
            .chain_update(self.agent_public)
            .chain_update(phone.x25519)
            .chain_update(phone.ed25519)
            .chain_update(nonce)
            .finalize()
            .into()
    }
}

/// The phone's keys for one pairing: X25519 for the key agreement, dropped
/// once paired, and Ed25519 for signing decisions, kept in secure storage.
pub struct PhoneKeys {
    x: StaticSecret,
    sign: SigningKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhonePublic {
    pub x25519: [u8; 32],
    pub ed25519: [u8; 32],
}

impl PhoneKeys {
    pub fn generate() -> Self {
        Self {
            x: StaticSecret::from(random::<32>()),
            sign: SigningKey::from_bytes(&random::<32>()),
        }
    }
    pub fn public(&self) -> PhonePublic {
        PhonePublic {
            x25519: PublicKey::from(&self.x).to_bytes(),
            ed25519: self.sign.verifying_key().to_bytes(),
        }
    }
    pub fn into_signer(self) -> PhoneSigner {
        PhoneSigner(self.sign)
    }
}

/// The phone's decision-signing key.
pub struct PhoneSigner(SigningKey);

impl PhoneSigner {
    pub fn from_bytes(seed: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(seed))
    }
    pub fn to_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.0.to_bytes())
    }
    pub fn public(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }
}

fn six_digits(personal: &[u8; 16], parts: &[&[u8]]) -> String {
    let mut st = blake2b_simd::Params::new().hash_length(32).personal(personal).to_state();
    for p in parts {
        st.update(p);
    }
    let n = u64::from_le_bytes(st.finalize().as_bytes()[..8].try_into().unwrap()) % 1_000_000;
    format!("{n:06}")
}

/// Proof of work for `POST /v1/channels`: SHA-256 over the domain, the
/// channel and the nonce must start with `bits` zero bits.
pub fn pow_ok(channel_id: &[u8], nonce: u64, bits: u32) -> bool {
    let h = Sha256::new()
        .chain_update(POW_DOMAIN)
        .chain_update(channel_id)
        .chain_update(nonce.to_le_bytes())
        .finalize();
    let lead = u128::from_be_bytes(h[..16].try_into().unwrap()).leading_zeros();
    lead >= bits
}

pub fn solve_pow(channel_id: &[u8], bits: u32) -> u64 {
    let mut nonce = u64::from_le_bytes(random::<8>());
    while !pow_ok(channel_id, nonce, bits) {
        nonce = nonce.wrapping_add(1);
    }
    nonce
}

// Pairing runs in four messages, so that neither side, nor anyone between
// them, can pick keys after seeing what the comparison code will depend on:
//
//   1. phone -> agent  commitment to the phone's keys and nonce
//   2. agent -> phone  the agent's nonce
//   3. phone -> agent  the phone's keys and nonce
//      (both screens show the code; the operator compares them)
//   4. agent -> phone  the operator's answer
//
// Someone in the middle gets one guess at a six-digit code per attempt.

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairCommit {
    pub commitment: String,
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairNonce {
    pub nonce: String,
    /// The first day both sides hold keys for.
    pub epoch: u64,
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairReveal {
    pub phone_x25519: String,
    pub phone_ed25519: String,
    pub nonce: String,
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairResult {
    pub accepted: bool,
    pub mac: String,
}

/// What pairing produces. Identical on both sides.
pub struct Paired {
    /// Six digits both screens show. If they differ, someone is in between.
    pub code: String,
    pub agent_public: [u8; 32],
    pub phone_signing: [u8; 32],
    pub chain: DayChain,
    confirm: Zeroizing<[u8; 32]>,
}

impl Paired {
    fn derive(
        offer: &PairingOffer,
        secret: &StaticSecret,
        peer: &[u8; 32],
        phone: &PhonePublic,
        agent_nonce: &[u8; 32],
        phone_nonce: &[u8; 32],
        epoch: u64,
    ) -> Result<Self> {
        let shared = secret.diffie_hellman(&PublicKey::from(*peer));
        ensure!(shared.was_contributory(), "invalid peer key");
        let mut st = hash32(TRANSCRIPT_PERSONAL);
        for part in [
            offer.relay_url.as_bytes(),
            offer.agent_name.as_bytes(),
            &offer.channel_id,
            &offer.agent_public,
            &phone.x25519,
            &phone.ed25519,
            agent_nonce,
            phone_nonce,
            &epoch.to_le_bytes(),
        ] {
            put(&mut st, part);
        }
        let transcript = st.finalize();
        let mut ikm = Zeroizing::new([0u8; 64]);
        ikm[..32].copy_from_slice(shared.as_bytes());
        ikm[32..].copy_from_slice(offer.pair_secret.as_ref());
        let key = hkdf32(transcript.as_bytes(), ikm.as_ref(), b"zipher-hitl-v2 chain start");
        Ok(Self {
            code: six_digits(PAIRED_PERSONAL, &[transcript.as_bytes()]),
            agent_public: offer.agent_public,
            phone_signing: phone.ed25519,
            chain: DayChain { epoch, key },
            confirm: hkdf32(transcript.as_bytes(), ikm.as_ref(), b"zipher-hitl-v2 confirm"),
        })
    }

    /// Agent, step 4: tell the phone what the operator answered.
    pub fn result(&self, accepted: bool) -> PairResult {
        PairResult { accepted, mac: b64(result_mac(&self.confirm, accepted).as_ref()) }
    }

    /// Lets the phone check the answer later without keeping other secrets.
    pub fn confirm_key(&self) -> &[u8; 32] {
        &self.confirm
    }
}

fn result_mac(confirm: &[u8; 32], accepted: bool) -> Zeroizing<[u8; 32]> {
    hkdf32(b"zipher-hitl-v2 result", confirm, if accepted { b"accepted" } else { b"refused" })
}

/// Phone: check the operator's answer. The relay cannot make one up.
pub fn verify_pair_result(confirm: &[u8; 32], result: &PairResult) -> Result<bool> {
    let got: [u8; 32] = unb64(&result.mac)?;
    ensure!(
        bool::from(got.ct_eq(result_mac(confirm, result.accepted).as_ref())),
        "pairing message failed verification"
    );
    Ok(result.accepted)
}

/// The phone's side while pairing.
pub struct PhonePairing {
    offer: PairingOffer,
    keys: PhoneKeys,
    nonce: [u8; 32],
}

impl PhonePairing {
    pub fn start(offer: PairingOffer) -> (Self, PairCommit) {
        let me = Self { offer, keys: PhoneKeys::generate(), nonce: random() };
        let commitment = me.offer.commitment(&me.keys.public(), &me.nonce);
        let mac = b64(&me.offer.mac(b"commit", &[&commitment]));
        (me, PairCommit { commitment: b64(&commitment), mac })
    }

    /// Step 3, after the agent's nonce arrived. Returns the phone's signing
    /// key, the shared result and the message to send.
    pub fn reveal(self, agent: &PairNonce, now: u64) -> Result<(PhoneSigner, Paired, PairReveal)> {
        let agent_nonce: [u8; 32] = unb64(&agent.nonce)?;
        self.offer.check_mac(b"nonce", &[&agent_nonce, &agent.epoch.to_le_bytes()], &agent.mac)?;
        ensure!(
            epoch_of(now).abs_diff(agent.epoch) <= 1,
            "The clocks on your phone and computer are more than a day apart. Fix them, then pair again."
        );
        let public = self.keys.public();
        let paired =
            Paired::derive(&self.offer, &self.keys.x, &self.offer.agent_public, &public, &agent_nonce, &self.nonce, agent.epoch)?;
        let mac = self.offer.mac(b"reveal", &[&public.x25519, &public.ed25519, &self.nonce]);
        let reveal = PairReveal {
            phone_x25519: b64(&public.x25519),
            phone_ed25519: b64(&public.ed25519),
            nonce: b64(&self.nonce),
            mac: b64(&mac),
        };
        Ok((self.keys.into_signer(), paired, reveal))
    }
}

/// The agent's side while pairing, once a phone has committed to its keys.
pub struct AgentPairing {
    commitment: [u8; 32],
    nonce: [u8; 32],
    epoch: u64,
}

impl AgentPairing {
    /// Step 2. The nonce is chosen only now, after the phone committed.
    pub fn answer(offer: &PairingOffer, commit: &PairCommit, now: u64) -> Result<(Self, PairNonce)> {
        let commitment: [u8; 32] = unb64(&commit.commitment)?;
        offer.check_mac(b"commit", &[&commitment], &commit.mac)?;
        let me = Self { commitment, nonce: random(), epoch: oldest_open_epoch(now) };
        let mac = b64(&offer.mac(b"nonce", &[&me.nonce, &me.epoch.to_le_bytes()]));
        let msg = PairNonce { nonce: b64(&me.nonce), epoch: me.epoch, mac };
        Ok((me, msg))
    }

    /// Check that the phone's keys are the ones it committed to.
    pub fn finish(&self, offer: &PairingOffer, agent: &AgentSecret, reveal: &PairReveal) -> Result<Paired> {
        let phone = PhonePublic { x25519: unb64(&reveal.phone_x25519)?, ed25519: unb64(&reveal.phone_ed25519)? };
        let nonce: [u8; 32] = unb64(&reveal.nonce)?;
        offer.check_mac(b"reveal", &[&phone.x25519, &phone.ed25519, &nonce], &reveal.mac)?;
        ensure!(
            bool::from(offer.commitment(&phone, &nonce).ct_eq(&self.commitment)),
            "the phone changed its keys while pairing"
        );
        VerifyingKey::from_bytes(&phone.ed25519).map_err(|_| anyhow!("invalid phone signing key"))?;
        Paired::derive(offer, &agent.0, &phone.x25519, &phone, &self.nonce, &nonce, self.epoch)
    }
}

// ---------------------------------------------------------------------------
// Encrypted messages
// ---------------------------------------------------------------------------

fn aad(kind: &str, channel_id: &ChannelId, id: &str) -> Vec<u8> {
    let mut a = Vec::with_capacity(80);
    a.extend_from_slice(PROTOCOL.as_bytes());
    a.push(0);
    a.extend_from_slice(kind.as_bytes());
    a.push(0);
    a.extend_from_slice(channel_id);
    a.extend_from_slice(id.as_bytes());
    a
}

/// Every message of a kind has one size, so ciphertext length says nothing
/// about the amount, memo or whether the phone approved.
pub const REQUEST_PAD: usize = 3072;
pub const DECISION_PAD: usize = 256;
pub const WAKE_PAD: usize = 512;
pub const UNPAIR_PAD: usize = 64;

/// An opaque message as stored by the relay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Sealed {
    pub nonce: String,
    pub ciphertext: String,
}

fn seal<T: Serialize>(key: &[u8; 32], aad: &[u8], message: &T, size: usize) -> Result<Sealed> {
    let mut body = Zeroizing::new(Vec::with_capacity(size));
    serde_json::to_writer(&mut *body, message)?;
    ensure!(body.len() <= size, "message too large");
    // JSON ignores trailing whitespace, so the receiver parses it unchanged.
    body.resize(size, b' ');
    let nonce: [u8; 24] = random();
    let ct = XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: &body, aad })
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok(Sealed { nonce: b64(&nonce), ciphertext: b64(&ct) })
}

fn open<T: serde::de::DeserializeOwned>(key: &[u8; 32], aad: &[u8], sealed: &Sealed) -> Result<T> {
    let nonce: [u8; 24] = unb64(&sealed.nonce)?;
    let ct = B64.decode(sealed.ciphertext.as_bytes()).map_err(|_| anyhow!("invalid base64"))?;
    let body = XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(&nonce), Payload { msg: &ct, aad })
        .map(Zeroizing::new)
        .map_err(|_| anyhow!("message failed authentication"))?;
    Ok(serde_json::from_slice(&body)?)
}

/// Characters that could make text on the approval screen say something other
/// than what it contains: controls, bidirectional overrides, and characters
/// that show as nothing.
pub fn misleading_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}'
            | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{2800}' | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}')
}

/// Whether paying this address shows the amount and recipient to everyone:
/// transparent (`t…`) and TEX (`tex…`) addresses.
pub fn is_public_address(address: &str) -> bool {
    address.starts_with('t')
}

/// What a shop's invoice says it is for. The wallet read it from the payment
/// service itself, but the shop wrote the text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Purchase {
    pub invoice_id: String,
    pub shop: Option<String>,
    pub item: Option<String>,
}

/// The send the agent wants approved. Every field is signed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub network: String,
    pub address: String,
    pub amount: u64,
    pub fee: u64,
    pub memo: Option<String>,
    pub context_id: Option<String>,
    pub tool: String,
    #[serde(default)]
    pub purchase: Option<Purchase>,
    pub created_at: u64,
    pub expires_at: u64,
}

pub fn new_approval_id() -> String {
    hex_lower(&random::<16>())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl ApprovalRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.approval_id.len() == 32 && self.approval_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid approval id"
        );
        ensure!(matches!(self.network.as_str(), "main" | "test"), "invalid network");
        ensure!(!self.address.is_empty() && self.address.len() <= MAX_ADDRESS_LEN, "invalid address");
        ensure!(self.address.bytes().all(|b| b.is_ascii_alphanumeric()), "invalid address");
        ensure!(self.amount > 0, "amount must be positive");
        ensure!(self.amount.checked_add(self.fee).is_some(), "amount overflow");
        if let Some(m) = &self.memo {
            ensure!(m.len() <= MAX_MEMO_BYTES, "memo too long");
            ensure!(!m.chars().any(|c| c != '\n' && misleading_char(c)), "memo contains hidden or control characters");
        }
        if let Some(c) = &self.context_id {
            ensure!(c.len() <= MAX_CONTEXT_LEN && !c.chars().any(misleading_char), "invalid context id");
        }
        ensure!(
            !self.tool.is_empty() && self.tool.len() <= MAX_TOOL_LEN
                && self.tool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid tool name"
        );
        if let Some(p) = &self.purchase {
            ensure!(!p.invoice_id.is_empty(), "invalid purchase");
            for (text, max) in [(Some(&p.invoice_id), MAX_INVOICE_LEN), (p.shop.as_ref(), MAX_SHOP_LEN), (p.item.as_ref(), MAX_ITEM_LEN)] {
                ensure!(text.is_none_or(|t| t.len() <= max && !t.chars().any(misleading_char)), "invalid purchase");
            }
        }
        ensure!(
            self.expires_at > self.created_at && self.expires_at - self.created_at <= MAX_REQUEST_TTL_SECS,
            "invalid expiry"
        );
        Ok(())
    }

    /// Hash both sides compute independently and the phone signs.
    pub fn proposal_hash(&self) -> [u8; 32] {
        let mut st = hash32(PROPOSAL_PERSONAL);
        put(&mut st, self.approval_id.as_bytes());
        put(&mut st, self.network.as_bytes());
        put(&mut st, self.address.as_bytes());
        st.update(&self.amount.to_le_bytes());
        st.update(&self.fee.to_le_bytes());
        put_opt(&mut st, &self.memo);
        put_opt(&mut st, &self.context_id);
        put(&mut st, self.tool.as_bytes());
        match &self.purchase {
            None => {
                st.update(&[0]);
            }
            Some(p) => {
                st.update(&[1]);
                put(&mut st, p.invoice_id.as_bytes());
                put_opt(&mut st, &p.shop);
                put_opt(&mut st, &p.item);
            }
        }
        st.update(&self.created_at.to_le_bytes());
        st.update(&self.expires_at.to_le_bytes());
        st.finalize().as_bytes().try_into().unwrap()
    }
}

/// Agent side: encrypt a request for the paired phone.
pub fn seal_request(day: &DayKeys, req: &ApprovalRequest) -> Result<Sealed> {
    req.validate()?;
    seal(&day.to_phone, &aad("request", &day.channel_id, &req.approval_id), req, REQUEST_PAD)
}

/// Phone side: decrypt and validate a request from the paired agent.
pub fn open_request(day: &DayKeys, approval_id: &str, sealed: &Sealed) -> Result<ApprovalRequest> {
    let req: ApprovalRequest = open(&day.to_phone, &aad("request", &day.channel_id, approval_id), sealed)?;
    ensure!(req.approval_id == approval_id, "approval id mismatch");
    req.validate()?;
    Ok(req)
}

/// The phone's answer, signed over the proposal hash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decision {
    pub approval_id: String,
    pub approved: bool,
    pub decided_at: u64,
    pub signature: String,
}

/// The signature also covers the agent's key, so a decision only means
/// something to the agent it was made for.
fn decision_message(agent_public: &[u8; 32], proposal_hash: &[u8; 32], approved: bool, decided_at: u64) -> Vec<u8> {
    let mut m = Vec::with_capacity(DECISION_DOMAIN.len() + 73);
    m.extend_from_slice(DECISION_DOMAIN);
    m.extend_from_slice(agent_public);
    m.extend_from_slice(proposal_hash);
    m.push(approved as u8);
    m.extend_from_slice(&decided_at.to_le_bytes());
    m
}

pub fn sign_decision(
    phone: &PhoneSigner,
    agent_public: &[u8; 32],
    req: &ApprovalRequest,
    approved: bool,
    decided_at: u64,
) -> Decision {
    let sig = phone.0.sign(&decision_message(agent_public, &req.proposal_hash(), approved, decided_at));
    Decision {
        approval_id: req.approval_id.clone(),
        approved,
        decided_at,
        signature: b64(&sig.to_bytes()),
    }
}

pub fn seal_decision(day: &DayKeys, decision: &Decision) -> Result<Sealed> {
    seal(&day.to_agent, &aad("decision", &day.channel_id, &decision.approval_id), decision, DECISION_PAD)
}

pub fn open_decision(day: &DayKeys, approval_id: &str, sealed: &Sealed) -> Result<Decision> {
    let d: Decision = open(&day.to_agent, &aad("decision", &day.channel_id, approval_id), sealed)?;
    ensure!(d.approval_id == approval_id, "approval id mismatch");
    Ok(d)
}

/// Signer side: accept a decision only if the pinned phone key signed this
/// exact request and the signer's own clock says it has not expired. Returns
/// whether it was approved. Use an approval once.
pub fn verify_decision(
    agent_public: &[u8; 32],
    phone_signing: &[u8; 32],
    own_request: &ApprovalRequest,
    d: &Decision,
    now: u64,
) -> Result<bool> {
    ensure!(d.approval_id == own_request.approval_id, "approval id mismatch");
    ensure!(now <= own_request.expires_at, "approval expired");
    ensure!(
        d.decided_at.saturating_add(CLOCK_SLACK_SECS) >= own_request.created_at
            && d.decided_at <= own_request.expires_at.saturating_add(CLOCK_SLACK_SECS),
        "the phone's clock is wrong"
    );
    let key = VerifyingKey::from_bytes(phone_signing).map_err(|_| anyhow!("invalid pinned key"))?;
    let sig = Signature::from_bytes(&unb64::<64>(&d.signature)?);
    let msg = decision_message(agent_public, &own_request.proposal_hash(), d.approved, d.decided_at);
    key.verify_strict(&msg, &sig)
        .map_err(|_| anyhow!("decision signature is invalid"))?;
    Ok(d.approved)
}

/// Which side a message comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Agent,
    Phone,
}

fn side_key(day: &DayKeys, from: Side) -> &[u8; 32] {
    match from {
        Side::Agent => &day.to_phone,
        Side::Phone => &day.to_agent,
    }
}

/// Left in a revoked mailbox, so the other side knows its peer unpaired and
/// not merely that the relay says so.
pub fn seal_unpair(day: &DayKeys, from: Side) -> Result<Sealed> {
    seal(side_key(day, from), &aad("unpair", &day.channel_id, ""), &true, UNPAIR_PAD)
}

pub fn verify_unpair(day: &DayKeys, from: Side, sealed: &Sealed) -> bool {
    open::<bool>(side_key(day, from), &aad("unpair", &day.channel_id, ""), sealed).unwrap_or(false)
}

/// Phone to agent: where to send the wake-up alert, or `None` to stop. Only
/// the agent can read it; the relay sees the target when a request is posted.
pub fn seal_wake(day: &DayKeys, target: &Option<wire::WakeTarget>) -> Result<Sealed> {
    if let Some(t) = target {
        t.validate()?;
    }
    seal(&day.to_agent, &aad("wake", &day.channel_id, ""), target, WAKE_PAD)
}

pub fn open_wake(day: &DayKeys, sealed: &Sealed) -> Result<Option<wire::WakeTarget>> {
    let target: Option<wire::WakeTarget> = open(&day.to_agent, &aad("wake", &day.channel_id, ""), sealed)?;
    if let Some(t) = &target {
        t.validate()?;
    }
    Ok(target)
}

// ---------------------------------------------------------------------------
// Relay wire types
// ---------------------------------------------------------------------------

pub mod wire {
    use anyhow::{ensure, Result};
    use serde::{Deserialize, Serialize};

    /// Largest opaque field the relay accepts, in base64 characters.
    pub const MAX_BLOB_CHARS: usize = 8192;
    /// Largest pairing message the relay accepts, in characters.
    pub const MAX_PAIR_CHARS: usize = 1024;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RegisterChannel {
        pub channel_id: String,
        pub agent_token_hash: String,
        pub phone_token_hash: String,
        /// A day's mailbox for an existing pairing: usable immediately.
        #[serde(default)]
        pub rotated: bool,
        /// Nonce for [`super::pow_ok`] over the decoded channel id.
        #[serde(default)]
        pub pow: u64,
    }

    /// Sent with 403 when a registration needs more work.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct WorkNeeded {
        pub error: String,
        pub pow_bits: u32,
    }

    /// One pairing step, opaque to the relay.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct PairStep {
        pub body: String,
    }

    /// Where a phone wants its wake-up alert sent.
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
    pub struct WakeTarget {
        pub platform: String,
        pub token: String,
        #[serde(default)]
        pub sandbox: bool,
    }

    impl WakeTarget {
        pub fn validate(&self) -> Result<()> {
            ensure!(self.platform == "apns", "unsupported push platform");
            ensure!(
                (32..=200).contains(&self.token.len()) && self.token.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid device token"
            );
            Ok(())
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PostRequest {
        pub approval_id: String,
        pub expires_at: u64,
        pub sealed: super::Sealed,
        /// Used once for the alert and not stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub wake: Option<WakeTarget>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PendingRequests {
        pub requests: Vec<PostRequest>,
    }

    /// Optional body of a revoke, and the body of the 410 it causes.
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct Revoked {
        #[serde(default)]
        pub proof: Option<super::Sealed>,
    }

    /// The single pairing message of protocol v1 (CLI 0.4.x and earlier).
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct PairResponseV1 {
        pub phone_x25519: String,
        pub phone_ed25519: String,
        pub mac: String,
    }
}

#[cfg(test)]
mod tests;
