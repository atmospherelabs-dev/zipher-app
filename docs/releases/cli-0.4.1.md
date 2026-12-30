# Zipher CLI and MCP server 0.4.1

Fixes problems that stopped new users and their agents. If you use 0.4.0 with Claude Code, update.

## MCP server

- Tells clients that it has tools. With 0.4.0, Claude Code connected but showed none of them.
- Works at once with a wallet that is already up to date. Before, payments were refused with `SYNC_REQUIRED` until the next block.
- `ZIPHER_TESTNET` accepts `1` or `true`, and refuses a value it does not understand. Before, anything but `1` meant mainnet.
- Failed calls also set MCP's own `isError` flag. Waiting for the phone's approval does not count as a failure.
- `is_syncing` turns false once the wallet is up to date.

## CLI

- A new wallet can show its balance and prepare payments right after its first sync.
- The balance shows change from a recent payment as pending. Before, a wallet could read 0 until that payment confirmed.
- `send propose` checks the spending limits before the balance.
- Clearer messages when the balance is too low or the wallet is not synced.
- `wallet init --testnet` prints a testnet MCP configuration and backup command.
- The MCP configuration that `wallet init` prints includes `OWS_PASSPHRASE`, read from your environment. Without it the server could not send.
- Logs go to stderr, so they no longer mix with `--human` output.
- `zipher-cli` works as a second name for `zipher`, so `npx @cipherpay/zipher-cli` runs.

## Documentation

- The README has a testnet walkthrough, a passphrase example that works and a complete MCP configuration.

Update with `npm install -g @cipherpay/zipher-cli@latest`, then restart your agent.
