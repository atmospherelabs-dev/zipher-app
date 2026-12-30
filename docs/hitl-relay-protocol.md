# Zipher phone approvals: relay protocol v2

Code: `rust/crates/hitl-protocol` (messages and cryptography),
`rust/crates/relay` (the relay), `rust/crates/engine/src/hitl.rs` (agent and
phone), `lib/services/hitl_watch_service.dart` (the app).

Version 2 replaces version 1. Pairings made with version 1 stop working in the
new app and CLI and have to be made again. The relay still serves version 1
to released clients.

## Goal

An agent running `zipher-mcp-server` asks the owner's phone before it pays.
The relay that carries the messages must learn nothing about the payment and
must not be able to approve, change or replay one.

## What pairing can and cannot do

Pairing links two separate wallets: the agent's (on the computer) and the
owner's (in the Zipher app). Neither side gains access to the other.

- **The phone's wallet:** the agent and the relay cannot read its seed, keys,
  balance or history, cannot send from it, and cannot change its settings.
- **The agent's wallet:** the phone cannot read it or send from it. A phone
  signature only lets the agent complete the one payment it proposed.
- **What a stolen secret gives:** `hitl.json` on the computer lets a thief read
  and post requests from that day on, never approve one. The phone's pairing
  can approve, but only this agent's requests. The relay's state file holds
  token hashes.

**Trust boundary.** Approval protects against an agent that misbehaves through
its tools. It does not protect against an agent that can run shell commands or
write files as the same OS user as the wallet: that agent can edit
`policy.toml` or `hitl.json`, delete `audit.sqlite` (the record the daily limit
is counted from), or read the wallet's own keys. Run the wallet and MCP server
as a separate OS user, or in a container, whose data directory the agent cannot
write, and pair from your own terminal.

## What asks the phone

With a phone paired, `approve_every_payment` (on by default) makes every
`propose_send` and `pay_invoice` in the MCP server wait for the phone. Tools
that cannot ask (`pay_url`, `pay_x402`, `swap_execute`, `session_open`) return
`APPROVAL_REQUIRED`. With it off, only payments above `approval_threshold` ask,
and the others pay up to that threshold. Spending limits are checked first in
both cases. CLI commands are run by the owner and do not ask the phone.

## Roles and keys

| Party | Holds | Never holds |
|---|---|---|
| Agent | today's chain key, the phone's public signing key | any key that can approve |
| Phone | today's chain key, its Ed25519 signing key (platform secure storage) | the agent's wallet keys |
| Relay | SHA-256 of each side's daily tokens, opaque messages until they expire | any key, plaintext or pairing secret |

## Pairing

The agent makes a channel id (16 random bytes), a pairing secret (32 random
bytes) and an X25519 key `A`, and shows them as a QR code
(`zipher://pair?v=2&…`) with a six-digit check code. The phone shows the check
code, the agent's name and the relay, and goes on after the owner confirms and
passes the app's unlock.

Four messages follow. Each of the first three carries an HMAC keyed with the
pairing secret.

1. **Commit** (phone): a hash of the phone's fresh X25519 and Ed25519 public
   keys and a random nonce.
2. **Nonce** (agent): the agent's own random nonce, chosen after the commitment,
   and the first day of the key chain.
3. **Reveal** (phone): the keys and nonce it committed to. The agent refuses
   anything else.
4. **Result** (agent): whether the operator accepted, proven with a key only
   the two sides have.

Before step 4 the phone shows a second six-digit code taken from the whole
exchange, and the operator types it into the terminal, which never prints it.
Neither side can choose
its keys after seeing the other's nonce, so someone who photographed the QR code
and answers in place of the owner's phone has one chance in a million per
attempt to show the right code, and trying again needs a new `zipher pair`.
Computing keys offline until the code matches does not work.

The phone stores nothing, and keeps its current pairing, until step 4 says
accepted. If the relay stops answering exactly then, or the app is closed before
it reads the result, the computer may be paired and the phone not. Payments that
need approval then stay blocked until the owner pairs again. Otherwise both sides drop their X25519 keys and the pairing secret. The QR
code opens nothing afterwards.

## Keys that change every day

Pairing ends in a chain key, from the X25519 result and the pairing secret. Each
UTC day's key is a one-way function of the day before. From a day's key come
that day's mailbox id, both bearer tokens and one encryption key per direction.

Both sides erase the keys of past days, keeping yesterday's only while a
request from before midnight can still be open. Keys stolen today therefore do
not open messages recorded on earlier days. They do open later ones: unpair if a
device is lost.

## Request and decision

- Encryption is XChaCha20-Poly1305 with a random nonce, bound to the protocol
  version, message kind, mailbox and approval id.
- A request holds the network, address, amount, fee, full memo, reference, tool
  and times. For a CipherPay invoice it also holds the invoice id and what the
  payment service says about the shop and item.
- Both sides refuse text with control characters (other than a newline in the
  memo), bidirectional overrides or invisible characters. The app labels which
  text the agent or the shop wrote.
- Both sides compute the proposal hash over every field themselves.
- The phone signs the hash, the agent it is for, the answer and the time with
  Ed25519. The agent checks that signature against its own copy of the
  proposal, and its own clock decides whether the request has expired. The
  agent accepts answers from a phone whose clock is up to 10 minutes off. A
  phone with a slow clock does not see requests made just after midnight UTC
  until its own day changes.
- An approval is used once, for the transaction that was proposed. A refusal,
  an invalid signature or an expiry drops the proposal.

The app shows one request at a time, keeps Approve inactive for a moment after
a request appears, warns when the recipient's address is public, and closes a
request that the agent withdrew.

## Relay API (`/v1`)

| Method | Path | Who | Purpose |
|---|---|---|---|
| POST | `/channels` | either | register a mailbox, with proof of work |
| POST / GET | `/channels/{c}/pair/{commit,nonce,reveal,result}` | the side whose step it is / the other | pairing messages |
| POST / GET | `/channels/{c}/wake` | phone / agent | encrypted note on how to wake the phone |
| POST / GET | `/channels/{c}/requests` | agent / phone | approval requests |
| POST | `/channels/{c}/requests/{id}/cancel` | agent | withdraw a request |
| POST / GET | `/channels/{c}/decisions/{id}` | phone / agent | encrypted answer, kept until the request expires |
| POST | `/channels/{c}/revoke` | either | unpair (410 afterwards) |

- Tokens go in `Authorization: Bearer`, compared in constant time with the
  stored hash. Bodies, tokens and client addresses are not logged.
- Registering costs a proof of work of 20 zero bits. The relay asks for up to
  26 while many are being made or it is filling up, in a 403 that says how many.
  Clients refuse to do more.
- Requests live 60 to 600 seconds. A mailbox holds 8 open requests. The relay
  holds 100,000 mailboxes and 20,000 messages. Beyond that, up to 40,000, it only
  takes the first message of a mailbox that holds none. When mailboxes run
  out, the longest idle one without messages makes room.
- Unused mailboxes go after an hour, unpaired ones after 10 minutes, all others
  26 hours after they were made.
- Token hashes are written to disk every 2 seconds and on shutdown. Messages
  live only in memory: after a restart the agent has to ask again.

An unpaired mailbox holds a note sealed by the side that left. The other side
forgets its pairing only when that note is genuine. A relay that merely answers
410 causes a warning. The agent remembers a genuine note: all its payments stay
blocked until the operator pairs again or runs `zipher unpair`. An approval counts
only while the phone that gave it is still paired.

A wallet server from before version 2 does not understand the new pairing and
acts as if no phone were paired. Restart it after updating.

## Metadata

| Signal | Protection |
|---|---|
| Amount, address, memo, fee, answer | Encrypted. Every message of a kind has one size: requests 3072 bytes, decisions 256, wake notes 512, unpair notes 64. |
| IP addresses | Both sides use Tor by default (`zipher pair --no-tor` and the app's "Private routing" switch turn it off). A route that asks for Tor never falls back to a direct one. |
| Linking days | Each day has a new mailbox and new tokens. Each mailbox has its own Tor circuits. |
| Polling | The phone checks at uneven intervals of 4 to 7 seconds while the app is open, whether or not anything is waiting. It checks yesterday's mailbox only while a request from before midnight can be open. |
| Unpairing | Closes today's mailbox and the next seven, each over its own circuit. |

The relay does learn that a mailbox is active, when, and how many requests it
carried that day. Timing can still link days: just after midnight UTC an open app
checks two mailboxes one after the other, and unpairing closes eight at about
the same moment.

Keys of past days are erased the next time each side runs. The file or keychain
entry is replaced; the disk or an earlier backup may keep the old contents.

### Push (opt-in, iOS)

The phone sends its push token to the agent, encrypted, in the mailbox it is
checking that day. The agent attaches it to each request so the relay can send
an alert that says only that an approval is waiting. The relay uses the token
for that alert and does not store it. With push on, the relay can still
recognise the same token on different days, and Apple sees when alerts arrive.
Leave push off to avoid both. The agent keeps using the last token it was given.
After you turn notifications off it stops at the first request made on a day
Zipher was opened, so one more alert can still go out.

Relay flags: `--apns-key AuthKey.p8 --apns-key-id ID --apns-team-id ID
[--apns-topic dev.atmospherelabs.zipher]`. Without them phones see requests
while Zipher is open.

## Known limits

- The trust boundary above.
- The phone's approval uses the app's normal unlock: Face ID, or the device
  passcode.
- A relay can refuse service or delay messages. Payments then wait or expire;
  none is approved.
- Self-hosting: the relay is one binary (`zipher-relay`). Use
  `zipher pair --relay-url <url>`; the app then names that relay and warns.
