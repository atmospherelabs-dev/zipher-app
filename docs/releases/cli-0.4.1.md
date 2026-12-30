# Zipher CLI and MCP server 0.4.1

- **Fixed:** the MCP server now tells clients that it has tools. With 0.4.0, Claude Code connected to the server but showed none of its tools, so an agent could not use the wallet.
- **Changed:** `zipher-cli` works as a second name for `zipher`, so `npx @cipherpay/zipher-cli` runs.
- **Docs:** the README now has a testnet walkthrough, a passphrase example that works and a complete MCP configuration.

Update with `npm install -g @cipherpay/zipher-cli@latest`, then restart your agent.
