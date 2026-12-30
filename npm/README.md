# @cipherpay/zipher-cli

Headless Zcash light wallet for AI agents. Shielded payments, spending policies, and x402 paywall access — from the command line or via MCP.

## Install

```bash
npm install -g @cipherpay/zipher-cli
```

Installs `zipher` (CLI, also available as `zipher-cli`) and `zipher-mcp-server` (MCP server for AI agents).

## Try it on testnet

Testnet coins (TAZ) are free and worth nothing. Add `--testnet` to every command:

```bash
# The wallet's vault needs a passphrase. Type it here (nothing is shown), or
# set it from a secret manager. Don't put it in a script or chat.
read -rs OWS_PASSPHRASE && export OWS_PASSPHRASE

zipher --testnet wallet init
zipher --testnet address          # paste the address into https://fauzec.com
zipher --testnet sync start       # run again after the coins arrive
zipher --testnet --human balance

zipher --testnet send propose --to <address> --amount 100000
zipher --testnet send confirm
zipher --testnet transactions     # height 0 means still confirming
```

After a payment, the change shows as pending until the payment confirms, usually within a few minutes. It can be the whole balance. Sync again to spend it.

Testnet and mainnet wallets are kept apart, in `~/.zipher/testnet` and `~/.zipher/mainnet`. For the MCP server, set `ZIPHER_TESTNET=1`.

## Quick start

These commands use mainnet, with real ZEC.

```bash
read -rs OWS_PASSPHRASE && export OWS_PASSPHRASE

# Create the encrypted wallet and a cautious spending policy
zipher wallet init

# Write down the recovery phrase, in a private terminal
zipher --human wallet backup --show-recovery

zipher sync start
zipher --human balance

# Send ZEC in two steps. Amounts are in zatoshis: 1000000 = 0.01 ZEC
zipher send propose --to <address> --amount 1000000
zipher send confirm

# Pay an API that answers 402 (x402 or MPP)
zipher pay https://api.example.com/premium/weather

# Swap ZEC to another asset
zipher swap quote --to USDC --chain base --amount 1000000 --recipient <address>
zipher swap execute --to USDC --chain base --amount 1000000 --recipient <address>

# Merge many small notes, so that larger payments fit in one transaction
zipher consolidate

# Ask your phone before payments made through the MCP server
zipher pair
```

## MCP server

For AI agent frameworks (Claude, Cursor, etc.), add to your MCP config:

```json
{
  "mcpServers": {
    "zipher": {
      "command": "zipher-mcp-server",
      "env": {
        "OWS_PASSPHRASE": "${OWS_PASSPHRASE}",
        "ZIPHER_TESTNET": "1"
      }
    }
  }
}
```

Remove `ZIPHER_TESTNET` to use mainnet. Claude Code replaces `${OWS_PASSPHRASE}` with the value from the terminal you start it in, so the passphrase stays out of the file. Other clients may not: check theirs.

The MCP server reads the wallet from the encrypted OWS vault created by `zipher wallet init`. It needs `OWS_PASSPHRASE` from the MCP host's secret storage; without it the read-only tools work and signing stays locked.

### Main MCP tools

| Tool | Description |
|------|-------------|
| `wallet_status` / `get_balance` / `sync_status` | Balance, sync height and lock state |
| `wallet_lock` | Clear the seed from memory. The agent cannot unlock it again |
| `propose_send` / `confirm_send` | Create a payment that fits the policy, then sign and send it |
| `hitl_status` | See whether a phone is paired |
| `pay_url` / `pay_x402` | Pay an x402 or MPP paywall |
| `pay_invoice` | Pay a CipherPay invoice or checkout link, once |
| `session_open` / `session_request` / `session_close` | Prepaid sessions |
| `swap_quote` / `swap_execute` / `swap_status` | Swaps through Near Intents |
| `shield_funds` | Move transparent ZEC into the shielded pool |
| `cipherpay_create_invoice` / `cipherpay_check_invoice` / `cipherpay_balance` | Take payments with CipherPay |

An agent cannot change the spending policy through MCP. Use `zipher policy` yourself.

### Security model

- **Encrypted vault** — seed phrase encrypted at rest (OWS standard)
- **Process hardening** — core dumps disabled, ptrace blocked
- **Spending policies** — per-transaction limits, daily caps, address allowlists
- **Phone approval** — with a paired Zipher phone, every `propose_send` and `pay_invoice` waits for your approval there. Paywalls, swaps and sessions cannot ask your phone, so they are refused while one is paired. To let payments up to `approval_threshold` through without asking, run `zipher policy set --field approve_every_payment --value false`. Without a paired phone, payments above the threshold are refused
- **Audit logging** — every agent action logged with timestamps
- **Lock/unlock** — seed cleared from memory when wallet is locked

## Spending policies

Default policy (created by `zipher wallet init`):

```toml
max_per_tx = 1000000      # 0.01 ZEC per transaction
daily_limit = 10000000     # 0.1 ZEC per day
approval_threshold = 5000000  # 0.05 ZEC requires human approval
approve_every_payment = true  # with a paired phone, ask it every time
allowlist = []             # Empty = any address allowed
```

The limits are checked before your phone is asked, so a payment above `max_per_tx` is refused without asking. To approve larger payments on your phone, raise the limits:

```bash
zipher policy set --field max_per_tx --value 10000000
zipher policy set --field daily_limit --value 20000000
```

The limits hold for every command that spends. If `policy.toml` cannot be read, payments stop.

## Supported platforms

| OS    | Arch  |
|-------|-------|
| macOS | ARM64 |
| macOS | x64   |
| Linux | x64   |
| Linux | ARM64 |

## Links

- [GitHub](https://github.com/atmospherelabs-dev/zipher-app)
- [CipherPay](https://cipherpay.app)
