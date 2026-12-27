#!/usr/bin/env node
// Drive zipher-mcp-server like an agent would: pay one CipherPay invoice.
//
//   ZIPHER_DATA_DIR=... OWS_WALLET=... OWS_PASSPHRASE=... \
//     node scripts/pay-invoice-smoke.mjs <zipher-mcp-server> <invoice-id-or-checkout-url>
//
// Nothing is signed until you type "y" after reviewing the proposal.
import { spawn } from 'node:child_process';
import readline from 'node:readline/promises';

const [server, invoice] = process.argv.slice(2);
if (!server || !invoice) {
  console.error('usage: node pay-invoice-smoke.mjs <zipher-mcp-server> <invoice-id-or-checkout-url>');
  process.exit(2);
}
// The #checkout= fragment is a capability for the merchant checkout; never send it.
const invoiceRef = invoice.split('#')[0];

const child = spawn(server, [], { stdio: ['pipe', 'pipe', 'inherit'], env: process.env });
const pending = new Map();
let nextId = 1;
readline.createInterface({ input: child.stdout }).on('line', (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  const p = pending.get(msg.id);
  if (!p) return;
  pending.delete(msg.id);
  msg.error ? p.reject(new Error(JSON.stringify(msg.error))) : p.resolve(msg.result);
});
child.on('exit', (code) => {
  for (const p of pending.values()) p.reject(new Error(`server exited (${code})`));
});

function rpc(method, params) {
  const id = nextId++;
  child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}
async function tool(name, args = {}) {
  const result = await rpc('tools/call', { name, arguments: args });
  const text = result?.content?.[0]?.text ?? '{}';
  try { return JSON.parse(text); } catch { return { error_code: 'UNPARSED', message: text }; }
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const zec = (zat) => (Number(zat) / 1e8).toFixed(8);

try {
  await rpc('initialize', {
    protocolVersion: '2024-11-05',
    capabilities: {},
    clientInfo: { name: 'pay-invoice-smoke', version: '1' },
  });
  child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');

  const tools = (await rpc('tools/list', {})).tools.map((t) => t.name);
  if (!tools.includes('pay_invoice')) throw new Error('this server build has no pay_invoice tool');

  const status = await tool('wallet_status');
  console.log('wallet:', JSON.stringify(status.data ?? status, null, 1));
  // "Engine not initialized" means no wallet; a summary missing during sync is fine.
  if (/Engine not initialized/.test(status.message ?? '')) throw new Error('no usable wallet in ZIPHER_DATA_DIR; run `zipher-cli wallet init` first');

  // Wait for the server's own sync to reach the tip.
  for (;;) {
    const s = (await tool('sync_status')).data ?? {};
    const behind = (s.latest_height ?? 0) - (s.synced_height ?? 0);
    process.stdout.write(`\rsync: ${s.synced_height ?? 0} / ${s.latest_height ?? 0}   `);
    if (s.latest_height > 0 && behind <= 3) break;
    await sleep(5000);
  }
  console.log('\nbalance:', JSON.stringify((await tool('get_balance')).data ?? {}));

  const proposal = await tool('pay_invoice', { invoice: invoiceRef, context_id: 'pay-invoice-smoke' });
  if (proposal.error_code !== 'SUCCESS') {
    console.error('pay_invoice refused:', proposal.error_code, proposal.message);
    process.exit(1);
  }
  const p = proposal.data;
  console.log('\n--- review ---');
  console.log('merchant:   ', p.invoice?.merchant, p.invoice?.merchant_origin ?? '');
  console.log('item:       ', p.invoice?.description);
  console.log('memo:       ', p.invoice?.memo);
  console.log('to:         ', p.address);
  console.log('amount:     ', p.send_amount, 'zat =', zec(p.send_amount), 'ZEC');
  console.log('network fee:', p.fee, 'zat');
  console.log('total:      ', p.total, 'zat =', zec(p.total), 'ZEC');
  console.log('expires:    ', p.invoice?.expires_at);
  if (p.status === 'approval_pending') console.log('(needs approval on your paired phone first)');

  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  const answer = (await rl.question('Sign and send this payment? [y/N] ')).trim().toLowerCase();
  rl.close();
  if (answer !== 'y') {
    console.log('Not sent.');
    process.exit(0);
  }

  let sent;
  for (;;) {
    sent = await tool('confirm_send', { proposal_id: p.proposal_id, context_id: 'pay-invoice-smoke' });
    if (sent.error_code !== 'APPROVAL_PENDING') break;
    console.log('waiting for phone approval…');
    await sleep(5000);
  }
  if (sent.error_code !== 'SUCCESS') {
    console.error('confirm_send:', sent.error_code, sent.message);
    process.exit(1);
  }
  const id = p.invoice?.invoice_id;
  console.log('txid:', sent.data.txid);

  // Follow the invoice until CipherPay confirms it.
  const base = process.env.CIPHERPAY_URL || 'https://api.cipherpay.app';
  let last = '';
  for (let i = 0; i < 180; i++) {
    const r = await fetch(`${base}/api/invoices/${id}/status`).then((x) => x.json()).catch(() => ({}));
    if (r.status && r.status !== last) {
      console.log(`${new Date().toISOString()} invoice ${r.status} (${r.received_zatoshis ?? 0}/${r.price_zatoshis ?? '?'} zat)`);
      last = r.status;
    }
    if (['confirmed', 'expired', 'underpaid', 'refunded', 'cancelled'].includes(r.status)) break;
    await sleep(10000);
  }
  if (last !== 'confirmed') {
    console.error(`Not confirmed (last status: ${last || 'unknown'}). The payment ${sent.data.txid} was sent: check it, do not pay again.`);
    process.exitCode = 1;
  }
} catch (e) {
  console.error('error:', e.message);
  process.exitCode = 1;
} finally {
  child.kill();
}
