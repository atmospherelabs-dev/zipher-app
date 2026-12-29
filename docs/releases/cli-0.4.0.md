# Zipher CLI and MCP server 0.4.0

Update if you use 0.3.x or older: those versions predate the NU8 network upgrade (Mainnet block 3,685,000).

## Fixed

- **NU8:** the wallet builds transactions for the current network.
- **Shielding:** `shield` pays the fee NU8 requires. Before, it failed without sending.
- **Spending limits:** `pay`, `x402 pay`, `swap execute` and `session open` now follow the same policy as `send`. An unreadable `policy.toml` or audit log stops the payment, and the amount plus fee is reserved before signing. In older versions these commands could ignore limits when the file could not be read, and `pay` did not count toward the daily limit.
- **Paying twice:** an invoice is paid at most once. After an unclear broadcast, the error names the transaction so you can check it first.
- **Phone approval:** a payment approved on the phone now goes through.
- **Oversized payments:** a payment with too many small notes is refused before signing, instead of locking the notes.
- **`sync start`:** it now exits when the wallet is up to date. Before, it kept running until Ctrl+C. If sync gives up, it returns an error instead of success.
- **`balance --human`:** the total includes the Ironwood pool, which it left out before. The JSON output was already correct.
- **MCP limits:** the MCP server applies the default limits when `policy.toml` is missing. Before, it applied none.

## New

- `pair` and `unpair`: approve larger MCP payments on your phone in Zipher. Requests are end-to-end encrypted and go through a relay that cannot read or approve them, over Tor by default.
- `pay_invoice` (MCP): pay a CipherPay invoice or checkout link.
- `consolidate`: merge many small notes in batches.

## Changed

- Without a `policy.toml`, every spending command and MCP tool uses the default limits: 0.01 ZEC per payment and 0.1 ZEC per day.
- `consolidate` returns `txids`, `notes_before`, `notes_after` and `fee`. It returned `txid`, `amount` and `fee`.
- Payments in USDC or USDT on BNB Chain are refused, because those tokens cannot settle them. USDC on Base works.
- The minimum interval between payments also holds between separate runs.

## Known limits

- Phone approval covers `propose_send` and `pay_invoice`. Paywalls, swaps and sessions above the threshold are refused.
- With the default limits, payments are refused before they are large enough to reach your phone. The README shows how to raise them.
