# Zipher CLI and MCP server 0.5.0

Your phone can approve your agent's payments. This needs an iPhone with the Zipher version released alongside this one.

## Phone approval

- `zipher pair` shows a QR code. Scan it in Zipher under More > Agent, check that both screens show the same code, then type the code from your phone.
- Every payment an agent makes with `propose_send` or `pay_invoice` waits for your yes or no on the phone. The phone signs the answer together with the amount, fee and address, so an answer cannot be reused for another payment.
- Requests are end-to-end encrypted and travel over Tor by default. The relay cannot read them.
- The spending limits are checked before the phone is asked.
- To let small payments through without asking, run `zipher policy set --field approve_every_payment --value false`.
- `zipher send` on your own command line does not ask the phone. Paywalls, swaps and sessions cannot ask it, so they are refused while a phone is paired.
- Pairings made with an earlier version stop working. Pair again.

## Removed

- The FROST shared wallet commands.

Update with `npm install -g @cipherpay/zipher-cli@latest`, then restart your agent.
