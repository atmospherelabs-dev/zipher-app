use std::io::{self, Read as _};

use anyhow::Result;
use secrecy::ExposeSecret;
use serde::Serialize;
use zcash_protocol::consensus::Network;

use crate::helpers::*;
use crate::market::get_ows_evm_address;
use crate::spend::{require_policy, Receipt, Spend};
use crate::{print_ok, Config};

fn read_402_body(body: &Option<String>) -> Result<String> {
    if let Some(b) = body {
        return Ok(b.clone());
    }
    let mut buf = String::new();
    io::stdin().lock().read_to_string(&mut buf)?;
    let trimmed = buf.trim().to_string();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!(
            "No 402 body provided. Pass --body '<JSON>' or pipe via stdin."
        ));
    }
    Ok(trimmed)
}

fn expected_network(cfg: &Config) -> &'static str {
    if cfg.network == Network::TestNetwork {
        "zcash:testnet"
    } else {
        "zcash:mainnet"
    }
}

pub async fn cmd_x402_propose(
    cfg: &Config,
    body: Option<String>,
    context_id: Option<String>,
) -> Result<()> {
    let raw = read_402_body(&body)?;
    let req = zipher_engine::x402::parse_402_response(&raw, expected_network(cfg))?;
    let amount = zipher_engine::x402::amount_zatoshis(&req)?;

    crate::wallet::cmd_send_propose(cfg, req.pay_to, amount, false, None, context_id, false).await
}

pub async fn cmd_x402_pay(
    cfg: &Config,
    body: Option<String>,
    context_id: Option<String>,
) -> Result<()> {
    require_policy(cfg)?;
    let raw = read_402_body(&body)?;
    let req = zipher_engine::x402::parse_402_response(&raw, expected_network(cfg))?;
    let amount = zipher_engine::x402::amount_zatoshis(&req)?;
    let address = req.pay_to.clone();
    let spend = Spend {
        action: "x402_pay",
        to: &address,
        payee: &address,
        amount,
        memo: None,
        context_id: &context_id,
    };
    // Refuse before any sync or download.
    spend.check(&cfg.data_dir, amount, 0)?;
    ensure_sapling_params(&cfg.data_dir).await?;
    sync_if_needed(cfg).await?;

    let receipt = spend.send(cfg, |_| Ok(())).await?;
    let (txid, send_amount, fee) = (receipt.txid, receipt.amount, receipt.fee);

    let payment_signature = zipher_engine::x402::build_payment_signature(&txid, &req);

    #[derive(Serialize)]
    struct X402PayResult {
        txid: String,
        payment_signature: String,
        amount: u64,
        fee: u64,
        address: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    }

    print_ok(
        X402PayResult {
            txid: txid.clone(),
            payment_signature: payment_signature.clone(),
            amount: send_amount,
            fee,
            address: address.clone(),
            warning: receipt.warning,
        },
        cfg.human,
        |r| {
            println!("x402 payment broadcast.");
            println!("  txid: {}", r.txid);
            println!(
                "  amount: {:.8} ZEC ({} zat)",
                r.amount as f64 / 1e8,
                r.amount
            );
            println!("  fee:    {:.8} ZEC ({} zat)", r.fee as f64 / 1e8, r.fee);
            println!();
            println!("PAYMENT-SIGNATURE header:");
            println!("  {}", r.payment_signature);
        },
    );

    zipher_engine::wallet::close().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// ZEC payment path (existing)
// ---------------------------------------------------------------------------

async fn pay_with_zec(
    cfg: &Config,
    client: &reqwest::Client,
    url: &str,
    http_method: &str,
    protocol: zipher_engine::payment::PaymentProtocol,
    context_id: Option<String>,
) -> Result<()> {
    let info = protocol.info()?;

    if cfg.human {
        eprintln!(
            "402 detected ({} protocol). {} zat to {}",
            info.protocol, info.amount, info.address
        );
    }

    let address = protocol.address()?;
    let amount = protocol.amount_zatoshis()?;

    let spend = Spend {
        action: "pay",
        to: &address,
        payee: &address,
        amount,
        memo: None,
        context_id: &context_id,
    };
    spend.check(&cfg.data_dir, amount, 0)?;
    ensure_sapling_params(&cfg.data_dir).await?;
    sync_if_needed(cfg).await?;

    let receipt = spend.send(cfg, |_| Ok(())).await?;
    let (txid, send_amount, fee) = (receipt.txid, receipt.amount, receipt.fee);

    let (cred_header, cred_value) = protocol.build_credential(&txid);

    let retry_resp = match http_method.to_uppercase().as_str() {
        "POST" => {
            client
                .post(url)
                .header(&cred_header, &cred_value)
                .send()
                .await
        }
        "PUT" => {
            client
                .put(url)
                .header(&cred_header, &cred_value)
                .send()
                .await
        }
        _ => {
            client
                .get(url)
                .header(&cred_header, &cred_value)
                .send()
                .await
        }
    }
    .map_err(|e| anyhow::anyhow!("Paid as {txid}, but the retry request failed: {e}. Do not pay again before checking it."))?;

    let retry_status = retry_resp.status();
    let response_body = retry_resp.text().await.unwrap_or_default();

    if cfg.human {
        println!("Payment complete ({} protocol).", info.protocol);
        println!("  txid:   {}", txid);
        println!("  amount: {:.8} ZEC", send_amount as f64 / 1e8);
        println!("  retry:  HTTP {}", retry_status);
        if response_body.len() < 2000 {
            println!("\nResponse:\n{}", response_body);
        } else {
            println!("\nResponse: ({} bytes)", response_body.len());
        }
    } else {
        print_ok(
            serde_json::json!({
                "txid": txid,
                "protocol": info.protocol,
                "amount_zatoshis": send_amount,
                "fee_zatoshis": fee,
                "warning": receipt.warning,
                "retry_status": retry_status.as_u16(),
                "response": response_body,
            }),
            false,
            |v| println!("{}", serde_json::to_string_pretty(&v).unwrap()),
        );
    }

    zipher_engine::wallet::close().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cross-chain EVM payment path (ZEC → swap → EVM x402)
// ---------------------------------------------------------------------------

/// Pay an EVM 402. Limits are in ZEC, so the price is converted at the current rate and
/// checked against them whether the token is already held or has to be swapped for.
/// One payment is reserved once: as the swap when there is one, otherwise at its ZEC value.
async fn pay_cross_chain(
    cfg: &Config,
    client: &reqwest::Client,
    url: &str,
    http_method: &str,
    evm_info: zipher_engine::evm_pay::EvmPaymentInfo,
    tokens: &[zipher_engine::swap::SwapToken],
    context_id: Option<String>,
) -> Result<()> {
    let zec_value = zipher_engine::evm_pay::zec_value(&evm_info, tokens)?;
    let payment = Spend {
        action: "pay_cross_chain",
        to: &evm_info.pay_to,
        payee: &evm_info.pay_to,
        amount: zec_value,
        memo: None,
        context_id: &context_id,
    };
    payment.check(&cfg.data_dir, zec_value, 0)?;

    let ows_wallet = std::env::var("OWS_WALLET").unwrap_or_else(|_| "default".to_string());
    let evm_address = ows_lib::get_wallet(&ows_wallet, None)
        .map_err(|e| anyhow::anyhow!("Cannot open OWS wallet '{ows_wallet}': {e}"))?
        .accounts
        .into_iter()
        .find(|a| a.chain_id.starts_with("eip155:"))
        .map(|a| a.address)
        .ok_or_else(|| anyhow::anyhow!("OWS wallet '{ows_wallet}' has no EVM address"))?;

    // An unknown balance must not be read as zero: that would start a swap.
    let balance = zipher_engine::evm_pay::get_erc20_balance(
        &evm_info.chain.rpc_url,
        &evm_info.asset_contract,
        &evm_address,
    )
    .await?;
    let required: u128 = evm_info.amount_raw.parse()?;

    let swap = if balance < required {
        Some(swap_for_payment(cfg, &evm_info, tokens, &evm_address, required, zec_value, &context_id).await?)
    } else {
        None
    };

    sign_and_request(cfg, client, url, http_method, &evm_info, &payment, &ows_wallet, &evm_address, swap.as_ref())
        .await
        .map_err(|e| match &swap {
            Some(swap) => anyhow::anyhow!(
                "{e:#} {:.8} ZEC was already swapped as {}: the {} is at {evm_address} on {}, and paying again will use it.",
                swap.amount as f64 / 1e8, swap.txid, evm_info.asset_symbol, evm_info.chain.name
            ),
            None => e,
        })
}

/// Sign the checked terms, reserving their value unless a swap already did, and repeat the
/// request with the payment.
#[allow(clippy::too_many_arguments)]
async fn sign_and_request(
    cfg: &Config,
    client: &reqwest::Client,
    url: &str,
    http_method: &str,
    evm_info: &zipher_engine::evm_pay::EvmPaymentInfo,
    payment: &Spend<'_>,
    ows_wallet: &str,
    evm_address: &str,
    swap: Option<&Receipt>,
) -> Result<()> {
    let zec_value = payment.amount;
    // Check the passphrase before reserving, so that a wrong one costs no budget.
    drop(read_seed(&cfg.data_dir)?);
    let passphrase = ows_passphrase()?;
    let authorization =
        zipher_engine::evm_pay::Authorization::new(evm_info, evm_address, now_unix_secs()?);
    let sign = || {
        ows_lib::sign_typed_data(
            ows_wallet,
            &evm_info.network,
            &authorization.typed_data(),
            Some(passphrase.expose_secret()),
            None,
            None,
        )
        .map(|signed| authorization.header(&signed.signature))
        .map_err(|e| anyhow::anyhow!("Cannot sign the payment: {e}"))
    };

    let mut header = ("", String::new());
    let mut warning = swap.and_then(|s| s.warning.clone());
    if swap.is_some() {
        header = sign()?;
        zipher_engine::audit::log_event(
            &cfg.data_dir,
            payment.action,
            Some(payment.to),
            None,
            None,
            payment.context_id.as_deref(),
            Some(&authorization.id()),
            None,
        )
        .ok();
    } else {
        let receipt = payment
            .reserve_and_sign(&cfg.data_dir, zec_value, 0, || async {
                header = sign()?;
                Ok(authorization.id())
            })
            .await?;
        warning = receipt.warning;
    }

    let response = match http_method.to_uppercase().as_str() {
        "POST" => client.post(url),
        "PUT" => client.put(url),
        _ => client.get(url),
    }
    .header(header.0, header.1)
    .send()
    .await
    .map_err(|e| anyhow::anyhow!("The signed payment was sent, but the request failed: {e}. It may still be collected; check before paying again."))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if cfg.human {
        println!("Cross-chain payment sent.");
        println!("  chain:  {} ({})", evm_info.chain.name, evm_info.network);
        println!("  asset:  {} ({})", evm_info.asset_symbol, evm_info.asset_contract);
        println!("  value:  {:.8} ZEC", zec_value as f64 / 1e8);
        if let Some(swap) = swap {
            println!("  swap:   {:.8} ZEC + {:.8} fee, txid {}", swap.amount as f64 / 1e8, swap.fee as f64 / 1e8, swap.txid);
        }
        println!("  retry:  HTTP {}", status);
        if body.len() < 2000 {
            println!("\nResponse:\n{}", body);
        } else {
            println!("\nResponse: ({} bytes)", body.len());
        }
    } else {
        print_ok(
            serde_json::json!({
                "chain": evm_info.chain.name,
                "asset": evm_info.asset_symbol,
                "amount": evm_info.amount_raw,
                "zec_value_zatoshis": zec_value,
                "swap_txid": swap.map(|s| &s.txid),
                "swap_amount_zatoshis": swap.map(|s| s.amount),
                "swap_fee_zatoshis": swap.map(|s| s.fee),
                "pay_to": evm_info.pay_to,
                "retry_status": status.as_u16(),
                "response": body,
                "warning": warning,
            }),
            false,
            |v| println!("{}", serde_json::to_string_pretty(&v).unwrap()),
        );
    }

    zipher_engine::wallet::close().await;
    Ok(())
}

/// Swap enough ZEC for the payment and wait until it has arrived. Returns the ZEC receipt.
async fn swap_for_payment(
    cfg: &Config,
    evm_info: &zipher_engine::evm_pay::EvmPaymentInfo,
    tokens: &[zipher_engine::swap::SwapToken],
    evm_address: &str,
    required: u128,
    zec_value: u64,
    context_id: &Option<String>,
) -> Result<Receipt> {
    let amount = zipher_engine::evm_pay::swap_input(zec_value);
    let spend = |to| Spend {
        action: "pay_cross_chain_swap",
        to,
        payee: &evm_info.pay_to,
        amount,
        memo: None,
        context_id,
    };
    // The swap needs a little more than the price, so check again before asking for a quote.
    spend(&evm_info.pay_to).check(&cfg.data_dir, amount, 0)?;
    ensure_sapling_params(&cfg.data_dir).await?;
    sync_if_needed(cfg).await?;
    auto_open(cfg).await?;

    let zec_token = zipher_engine::swap::find_zec_token(tokens)
        .ok_or_else(|| anyhow::anyhow!("ZEC not found in swap tokens"))?;
    let dest_token = zipher_engine::evm_pay::target_token(evm_info, tokens)?;
    let refund_addr = zipher_engine::query::get_addresses()
        .await?
        .first()
        .map(|a| a.address.clone())
        .ok_or_else(|| anyhow::anyhow!("No ZEC address for a refund"))?;
    let quote = zipher_engine::swap::get_quote(
        &zec_token.asset_id,
        &dest_token.asset_id,
        &amount.to_string(),
        evm_address,
        &refund_addr,
        100,
    )
    .await?;
    let least: u128 = quote.min_amount_out.as_deref().unwrap_or(&quote.amount_out).parse()?;
    if least < required {
        return Err(anyhow::anyhow!(
            "The swap may return only {least} of the {required} needed. Nothing was sent; try again later."
        ));
    }
    if cfg.human {
        eprintln!(
            "  Swapping {:.8} ZEC for {} on {}",
            amount as f64 / 1e8,
            evm_info.asset_symbol,
            evm_info.chain.name
        );
    }

    let deposit = quote.deposit_address.as_str();
    let receipt = spend(deposit)
        .send(cfg, |send_amount| quote.validate_for_funding(send_amount))
        .await?;
    let txid = receipt.txid.clone();
    // The wait below takes minutes and may be interrupted.
    eprintln!("ZEC sent as {txid}; waiting for the swap at {deposit}.");
    zipher_engine::swap::submit_deposit(&txid, deposit).await.ok();

    for i in 0..30 {
        tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
        if let Ok(status) = zipher_engine::swap::get_status(deposit).await {
            if cfg.human && i % 3 == 0 {
                eprintln!("  Swap status: {}", status.status);
            }
            if status.is_success() {
                return Ok(receipt);
            }
            if status.is_terminal() {
                return Err(anyhow::anyhow!(
                    "The swap ended as {} and the payment was not made. ZEC sent as {txid} to {deposit}.",
                    status.status
                ));
            }
        }
    }
    Err(anyhow::anyhow!(
        "The swap has not finished after 5 minutes and the payment was not made. ZEC sent as {txid}. \
         Wait for `zipher-cli swap status --deposit-address {deposit}` to succeed before paying again, \
         or the ZEC will be swapped twice."
    ))
}

pub async fn cmd_pay(
    cfg: &Config,
    url: String,
    context_id: Option<String>,
    http_method: String,
) -> Result<()> {
    require_policy(cfg)?;

    let client = reqwest::Client::new();
    let initial_resp = match http_method.to_uppercase().as_str() {
        "POST" => client.post(&url).send().await,
        "PUT" => client.put(&url).send().await,
        _ => client.get(&url).send().await,
    }
    .map_err(|e| anyhow::anyhow!("HTTP request failed: {}", e))?;

    if initial_resp.status() != reqwest::StatusCode::PAYMENT_REQUIRED {
        let status = initial_resp.status();
        let body = initial_resp.text().await.unwrap_or_default();
        if status.is_success() {
            println!("{}", body);
            return Ok(());
        }
        return Err(anyhow::anyhow!(
            "Expected HTTP 402, got {}: {}",
            status,
            body
        ));
    }

    let mut headers = std::collections::HashMap::new();
    for (k, v) in initial_resp.headers() {
        if let Ok(val) = v.to_str() {
            headers.insert(k.as_str().to_lowercase(), val.to_string());
        }
    }
    let body = initial_resp.text().await.unwrap_or_default();

    let network = expected_network(cfg);
    let zec_protocol = zipher_engine::payment::detect_protocol(&headers, &body, network);

    match zec_protocol {
        Ok(protocol) => pay_with_zec(cfg, &client, &url, &http_method, protocol, context_id).await,
        Err(zec_err) => match zipher_engine::evm_pay::parse_evm_x402(&body) {
            Ok(evm_info) => {
                if cfg.human {
                    eprintln!(
                        "402 detected: {} {} on {} (chain {})",
                        evm_info.amount_raw,
                        evm_info.asset_symbol,
                        evm_info.chain.name,
                        evm_info.chain.chain_id
                    );
                }
                if cfg.network != Network::MainNetwork {
                    return Err(anyhow::anyhow!(
                        "This payment is in real {} on {}, which a testnet wallet cannot make.",
                        evm_info.asset_symbol,
                        evm_info.chain.name
                    ));
                }
                let tokens = zipher_engine::swap::get_tokens().await?;
                pay_cross_chain(cfg, &client, &url, &http_method, evm_info, &tokens, context_id)
                    .await
            }
            Err(evm_err) => Err(anyhow::anyhow!(
                "No supported payment method found. Zcash: {zec_err}. EVM chains: {evm_err}."
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// Sweep: EVM chain → ZEC (back to the vault)
// ---------------------------------------------------------------------------

pub async fn cmd_sweep(
    cfg: &Config,
    token_symbol: String,
    chain: String,
    ows_wallet: String,
) -> Result<()> {
    let evm_address = get_ows_evm_address(&ows_wallet).await?;

    let evm_chain = match chain.to_lowercase().as_str() {
        "base" => zipher_engine::evm_pay::BASE_MAINNET,
        "bsc" | "bnb" => zipher_engine::evm_pay::BSC_MAINNET,
        _ => {
            return Err(anyhow::anyhow!(
                "Unsupported chain '{}'. Use: base, bsc",
                chain
            ))
        }
    };

    // Find the token contract address from NEAR Intents token list
    let tokens = zipher_engine::swap::get_tokens().await?;
    let token = tokens
        .iter()
        .find(|t| {
            t.symbol.eq_ignore_ascii_case(&token_symbol)
                && t.blockchain
                    .eq_ignore_ascii_case(&evm_chain.near_intents_blockchain)
        })
        .ok_or_else(|| anyhow::anyhow!("{} on {} not found in swap tokens", token_symbol, chain))?;

    let contract = zipher_engine::evm_pay::token_contract(&token_symbol, evm_chain.chain_id)
        .unwrap_or_else(|| {
            if cfg.human {
                eprintln!("Warning: unknown token contract for {} on chain {}. Sweep may not detect balance.", token_symbol, chain);
            }
            ""
        });

    if !contract.is_empty() {
        let balance =
            zipher_engine::evm_pay::get_erc20_balance(evm_chain.rpc_url, contract, &evm_address)
                .await?;

        let decimals = match token_symbol.to_uppercase().as_str() {
            "USDC" | "USDT" => 6u32,
            _ => 18,
        };
        let human_balance = balance as f64 / 10f64.powi(decimals as i32);

        if cfg.human {
            eprintln!(
                "Balance: {:.6} {} on {} (wallet {})",
                human_balance,
                token_symbol,
                evm_chain.name,
                &evm_address[..10]
            );
        }

        if balance == 0 {
            if cfg.human {
                println!("Nothing to sweep — zero balance.");
            }
            return Ok(());
        }
    }

    // Get ZEC address for receiving the swap
    ensure_sapling_params(&cfg.data_dir).await?;
    auto_open(cfg).await?;

    let addresses = zipher_engine::query::get_addresses().await?;
    let zec_address = addresses
        .first()
        .map(|a| a.address.clone())
        .ok_or_else(|| anyhow::anyhow!("No ZEC address available"))?;

    let zec_token = zipher_engine::swap::find_zec_token(&tokens)
        .ok_or_else(|| anyhow::anyhow!("ZEC not found in swap tokens"))?;

    if cfg.human {
        eprintln!(
            "Sweeping {} on {} → ZEC at {}",
            token_symbol,
            evm_chain.name,
            &zec_address[..20]
        );
        eprintln!("  This will swap via NEAR Intents back to your shielded wallet.");
        eprintln!();
        eprintln!("  To execute, use NEAR Intents reverse swap:");
        eprintln!("    Origin:      {} on {}", token_symbol, evm_chain.name);
        eprintln!("    Destination: ZEC (shielded)");
        eprintln!("    Recipient:   {}", &zec_address[..30]);
        eprintln!();
        eprintln!("  Note: Reverse swaps (EVM → ZEC) require depositing the ERC-20 token");
        eprintln!("  to a NEAR Intents deposit address on {}.", evm_chain.name);
        eprintln!("  This requires an ERC-20 transfer signed via OWS.");

        // Get a quote for visibility
        if !contract.is_empty() {
            let balance = zipher_engine::evm_pay::get_erc20_balance(
                evm_chain.rpc_url,
                contract,
                &evm_address,
            )
            .await
            .unwrap_or(0);

            if balance > 0 {
                match zipher_engine::swap::get_quote(
                    &token.asset_id,
                    &zec_token.asset_id,
                    &balance.to_string(),
                    &zec_address,
                    &evm_address,
                    100,
                )
                .await
                {
                    Ok(quote) => {
                        eprintln!();
                        eprintln!(
                            "  Quote: {} {} → ~{} ZEC",
                            balance, token_symbol, quote.amount_out
                        );
                        eprintln!("  Deposit to: {}", quote.deposit_address);
                    }
                    Err(e) => {
                        eprintln!("  Could not get sweep quote: {}", e);
                    }
                }
            }
        }
    }

    println!(
        "Sweep quote displayed. Execute with: zipher-cli swap execute --to ZEC --chain zcash ..."
    );
    zipher_engine::wallet::close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Wallet(std::path::PathBuf);
    impl Wallet {
        fn new(name: &str, policy: &str) -> (Self, Config) {
            let path = std::env::temp_dir().join(format!("zipher-cli-pay-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("policy.toml"), policy).unwrap();
            let cfg = Config {
                data_dir: path.to_str().unwrap().into(),
                server_url: "https://no-network.invalid".into(),
                network: Network::MainNetwork,
                human: false,
            };
            (Self(path), cfg)
        }
        /// Only the policy and the audit log: no parameters fetched, no wallet opened.
        fn untouched(&self) -> bool {
            std::fs::read_dir(&self.0).unwrap().all(|f| {
                let name = f.unwrap().file_name().into_string().unwrap();
                name == "policy.toml" || name.starts_with("audit.sqlite")
            })
        }
    }
    impl Drop for Wallet {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const PAYEE: &str = "0x1234567890abcdef1234567890abcdef12345678";

    fn evm_402() -> String {
        serde_json::json!({"x402Version": 1, "accepts": [{
            "scheme": "exact", "network": "eip155:8453", "amount": "10000000", "payTo": PAYEE,
            "asset": "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
            "extra": {"name": "USD Coin", "version": "2"},
        }]})
        .to_string()
    }

    fn zec_402(address: &str) -> String {
        serde_json::json!({"x402Version": 2, "accepts": [{
            "scheme": "exact", "network": "zcash:mainnet", "asset": "ZEC",
            "amount": "5000", "payTo": address, "maxTimeoutSeconds": 60,
        }]})
        .to_string()
    }

    async fn pay_ten_dollars(cfg: &Config, zec_price: Option<f64>) -> String {
        let token = |id: &str, symbol: &str, chain: &str, decimals, price| zipher_engine::swap::SwapToken {
            asset_id: id.into(), symbol: symbol.into(), blockchain: chain.into(), decimals, price, icon: None,
        };
        let tokens = [
            token("nep141:zec.omft.near", "ZEC", "zec", 8, zec_price),
            token("usdc", "USDC", "base", 6, Some(1.0)),
        ];
        let info = zipher_engine::evm_pay::parse_evm_x402(&evm_402()).unwrap();
        pay_cross_chain(cfg, &reqwest::Client::new(), "http://127.0.0.1:1", "GET", info, &tokens, None)
            .await
            .unwrap_err()
            .to_string()
    }

    // Ten dollars at $50 per ZEC is 20,000,000 zatoshis.
    #[tokio::test]
    async fn an_evm_payment_is_held_to_the_zec_limits() {
        for (name, policy, code) in [
            ("max", "max_per_tx = 19999999\n", "POLICY_EXCEEDED"),
            ("daily", "max_per_tx = 0\ndaily_limit = 19999999\n", "POLICY_EXCEEDED"),
            ("approval", "max_per_tx = 0\ndaily_limit = 0\napproval_threshold = 19999999\n", "APPROVAL_REQUIRED"),
            ("allow", "max_per_tx = 0\ndaily_limit = 0\nallowlist = [\"0x0000000000000000000000000000000000000001\"]\n", "ADDRESS_NOT_ALLOWED"),
            ("context", "require_context_id = true\n", "CONTEXT_REQUIRED"),
            ("corrupt", "max_per_tx = [broken", "policy.toml"),
        ] {
            let (wallet, cfg) = Wallet::new(name, policy);
            let error = pay_ten_dollars(&cfg, Some(50.0)).await;
            assert!(error.contains(code), "{name}: {error}");
            assert!(wallet.untouched(), "{name}");
        }
        let (_wallet, cfg) = Wallet::new("price", "");
        assert!(pay_ten_dollars(&cfg, None).await.contains("No current price"));
    }

    #[test]
    fn an_allowlisted_evm_payee_matches_in_any_case() {
        let policy = zipher_engine::policy::SpendingPolicy {
            allowlist: vec![PAYEE.to_uppercase().replace("0X", "0x")],
            ..Default::default()
        };
        zipher_engine::policy::check_proposal(&policy, PAYEE, 1, &None, 0).unwrap();
    }

    #[tokio::test]
    async fn a_corrupt_policy_stops_every_paying_command_before_the_network() {
        let (wallet, cfg) = Wallet::new("commands", "max_per_tx = [broken");
        let address = "u1payee".to_string();
        let errors = [
            cmd_pay(&cfg, "http://127.0.0.1:1".into(), None, "GET".into()).await,
            cmd_x402_pay(&cfg, Some(zec_402(&address)), None).await,
            crate::swap::cmd_swap_execute(&cfg, "USDC".into(), None, 1, PAYEE.into(), 100, None).await,
            crate::session::cmd_session_open(&cfg, "http://127.0.0.1:1".into(), 1, "m".into(), address, None).await,
        ];
        for error in errors {
            assert!(error.unwrap_err().to_string().contains("policy.toml"));
        }
        // A command that edits the policy must not replace a file it cannot read.
        assert!(crate::policy::cmd_policy_set(&cfg, "daily_limit".into(), "5".into()).await.is_err());
        assert_eq!(std::fs::read_to_string(wallet.0.join("policy.toml")).unwrap(), "max_per_tx = [broken");
        assert!(wallet.untouched());
    }

    /// Serves one canned 402 per connection.
    fn paywall(body: String) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = conn.read(&mut [0u8; 4096]);
            let _ = write!(conn, "HTTP/1.1 402 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        });
        url
    }

    #[tokio::test]
    async fn pay_refuses_a_zec_price_over_the_limit_before_opening_the_wallet() {
        let address = <zcash_address::ZcashAddress as zcash_address::ToAddress>::from_sapling(
            zcash_protocol::consensus::NetworkType::Main, [7u8; 43]).encode();
        let (wallet, cfg) = Wallet::new("zec", "max_per_tx = 4999\n");
        let error = cmd_pay(&cfg, paywall(zec_402(&address)), None, "GET".into()).await.unwrap_err();
        assert!(error.to_string().contains("POLICY_EXCEEDED"), "{error}");
        let error = cmd_x402_pay(&cfg, Some(zec_402(&address)), None).await.unwrap_err();
        assert!(error.to_string().contains("POLICY_EXCEEDED"), "{error}");
        assert!(wallet.untouched());
    }
}
