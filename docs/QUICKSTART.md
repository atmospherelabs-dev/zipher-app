# zipher-cli — Quickstart

Headless Zcash light wallet for AI agents.
No full node. No cloud custody. Keys never leave your machine.

---

## Prerequisites

- **Rust** 1.75+ (`rustup.rs`)
- **Protobuf compiler** (`brew install protobuf` / `apt install protobuf-compiler`)

## 1. Build

```bash
git clone https://github.com/atmospherelabs-dev/zipher-app.git
cd zipher-app/rust
cargo build -p zipher-cli --release
```

The binary lands at `target/release/zipher-cli`. Add it to your `PATH` or use it directly.

## 2. Sapling parameters

Sapling proving parameters (~50 MB) are required for shielded transactions.
They are **downloaded automatically** the first time you create a wallet or send a transaction.

If you prefer to download them manually:

```bash
mkdir -p ~/.zipher
curl -L -o ~/.zipher/sapling-spend.params https://download.z.cash/downloads/sapling-spend.params
curl -L -o ~/.zipher/sapling-output.params https://download.z.cash/downloads/sapling-output.params
```

## 3. Initialize a wallet

```bash
# Testnet (recommended for first run)
zipher-cli --testnet wallet init

# Mainnet
zipher-cli wallet init
```

`wallet init` creates or reuses an encrypted OWS mnemonic wallet. It needs a nonempty `OWS_PASSPHRASE` and
uses the vault wallet named `default` unless `OWS_WALLET` says otherwise. See
[CLI and MCP wallet credentials](cli-wallet-security.md).

To use a named vault wallet:

```bash
export OWS_WALLET=my-agent-wallet
export OWS_PASSPHRASE   # set it from a secret manager
zipher-cli wallet init
```

The Zcash wallet DB lives in `~/.zipher/<network>`. The seed lives in the OWS vault.

## 4. Sync

```bash
zipher-cli --testnet sync start
```

First sync takes a few minutes. Ctrl+C to stop — it resumes where it left off.

## 5. Check balance

```bash
zipher-cli --testnet --human balance
```

## 6. Send ZEC

Two-step flow: propose (no seed needed), then confirm (seed required).

```bash
# Step 1: Create proposal
zipher-cli --testnet send propose \
  --to <ADDRESS> \
  --amount 100000 \
  --context-id "my-payment"

# Step 2: Sign & broadcast with the OWS vault
zipher-cli --testnet send confirm
```

The seed is decrypted from the OWS vault selected by `OWS_WALLET` / `OWS_PASSPHRASE`.

> **Tip:** Run propose and confirm back-to-back. Proposals expire after ~50 blocks (~60 min).

## 6b. Pay an HTTP 402 paywall (x402)

When an API returns HTTP 402 with an x402 payment body:

```bash
# One-step: parse the 402 body, pay, get the PAYMENT-SIGNATURE header
zipher-cli x402 pay \
  --body '{"x402Version":2,"accepts":[{"scheme":"exact","network":"zcash:mainnet","asset":"ZEC","amount":"100000","payTo":"u1...","maxTimeoutSeconds":120}]}' \
  --context-id "api-access"
```

Returns `txid` and `payment_signature`. Add the signature as a `PAYMENT-SIGNATURE` header when retrying the original request.

Or two-step (review before paying):

```bash
# Step 1: Parse and propose (no seed needed)
zipher-cli x402 propose --body '<402 JSON>'

# Step 2: Confirm (same as regular send confirm)
zipher-cli send confirm
```

## 7. Spending policy

Set guardrails before giving an agent access:

```bash
# Max 0.01 ZEC per transaction
zipher-cli --testnet policy set --field max_per_tx --value 1000000

# Max 0.05 ZEC per day
zipher-cli --testnet policy set --field daily_limit --value 5000000

# Restrict to specific addresses
zipher-cli --testnet policy add-allowlist --address <ADDRESS>

# View current policy
zipher-cli --testnet policy show
```

## 8. Audit log

Every propose and confirm is logged with timestamps, amounts, and context IDs:

```bash
zipher-cli --testnet --human audit
```

---

## Agent integration

### MCP Server (Cursor, Claude Desktop, etc.)

```bash
cargo build -p zipher-mcp-server --release
```

Add to your MCP client config:

```json
{
  "mcpServers": {
    "zipher": {
      "command": "/path/to/zipher-mcp-server",
      "env": {
        "OWS_WALLET": "default",
        "ZIPHER_TESTNET": "1"
      }
    }
  }
}
```

The MCP server decrypts the seed from the OWS vault. It needs `OWS_PASSPHRASE` from
the MCP host's secret storage; without it signing stays locked. Tools exposed include `wallet_status`, `get_balance`, `propose_send`, `confirm_send`, `shield_funds`, `get_transactions`, `sync_status`, `validate_address`, `pay_x402`, swaps, sessions, and CipherPay helpers.

### OpenClaw

Copy the `skills/zipher-operator/` directory into your OpenClaw skills folder. The skill wraps `zipher-cli` with a guarded send flow:

1. Agent calls `check_status.sh` — verify sync + balance
2. Agent calls `send_preflight.sh` — create proposal, review details
3. Human approves (or agent confirms if within policy)
4. Agent calls `confirm_send.sh` — sign and broadcast

See `skills/zipher-operator/SKILL.md` for full instructions.

---

## Global flags

| Flag | Description |
|------|-------------|
| `--testnet` | Use Zcash testnet |
| `--data-dir <PATH>` | Custom wallet directory (default: `~/.zipher/mainnet`) |
| `--server <URL>` | Override lightwalletd server |
| `--human` | Human-readable output instead of JSON |

All commands output JSON by default (machine-parseable). Add `--human` for readable output.

## Default servers

| Network | Lightwalletd |
|---------|-------------|
| Mainnet | `rpc.zecblock.com:443` |
| Testnet | `testnet.rpc.zecblock.com:443` |

Powered by [CipherScan](https://cipherscan.app) infrastructure.

---

## Full command reference

See [`skills/zipher-operator/references/cli-commands.md`](../skills/zipher-operator/references/cli-commands.md) for every command and flag.

## Architecture

See [`docs/agent-wallet-prd.md`](agent-wallet-prd.md) for the full product requirements document, security model, and roadmap.
