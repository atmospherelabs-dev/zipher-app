//! Multi-chain x402 detection and cross-chain funding.
//!
//! When an x402 paywall requires payment on an EVM chain (e.g. USDC on Base),
//! this module detects the requirement, estimates how much ZEC to swap, and
//! checks on-chain balances. The payment itself is an EIP-3009
//! TransferWithAuthorization, built here from the terms that were checked and signed by the
//! caller, so the amount cannot change between the policy check and the signature.
//!
//! The mental model: Zcash is the vault. The agent moves just what it needs
//! to whatever chain, does the job, and sweeps the change back.

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::swap;

// ---------------------------------------------------------------------------
// Known EVM chain configs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EvmChain {
    pub chain_id: u64,
    pub name: &'static str,
    pub rpc_url: &'static str,
    pub near_intents_blockchain: &'static str,
}

pub const BASE_MAINNET: EvmChain = EvmChain {
    chain_id: 8453,
    name: "Base",
    rpc_url: "https://mainnet.base.org",
    near_intents_blockchain: "base",
};

pub const BSC_MAINNET: EvmChain = EvmChain {
    chain_id: 56,
    name: "BNB Smart Chain",
    rpc_url: "https://bsc-dataseed.binance.org",
    near_intents_blockchain: "bsc",
};

pub fn chain_from_network(network: &str) -> Option<EvmChain> {
    match network {
        "eip155:8453" => Some(BASE_MAINNET),
        "eip155:56" => Some(BSC_MAINNET),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// x402 EVM payment detection
// ---------------------------------------------------------------------------

/// Tokens we pay with. The contract decides what an amount means: the name a server gives
/// is only used for its signing domain.
struct PaymentToken {
    chain_id: u64,
    symbol: &'static str,
    contract: &'static str,
    decimals: u32,
    /// Whether the contract has EIP-3009 transferWithAuthorization, which x402 "exact" needs.
    /// The Binance-pegged tokens do not (checked on chain 2026-12-27).
    signed_transfers: bool,
}

const PAYMENT_TOKENS: &[PaymentToken] = &[
    PaymentToken {
        chain_id: 8453,
        symbol: "USDC",
        contract: "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
        decimals: 6,
        signed_transfers: true,
    },
    PaymentToken {
        chain_id: 56,
        symbol: "USDT",
        contract: "0x55d398326f99059fF775485246999027B3197955",
        decimals: 18,
        signed_transfers: false,
    },
    PaymentToken {
        chain_id: 56,
        symbol: "USDC",
        contract: "0x8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d",
        decimals: 18,
        signed_transfers: false,
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvmPaymentInfo {
    pub network: String,
    pub asset_contract: String,
    pub asset_symbol: String,
    pub amount_raw: String,
    pub decimals: u32,
    pub pay_to: String,
    pub chain: EvmChainInfo,
    /// EIP-712 domain of the token, as the server gives it. A wrong one only makes the
    /// signature invalid.
    pub domain_name: String,
    pub domain_version: String,
    pub max_timeout_seconds: u64,
    /// x402 protocol version of the 402, which decides the reply's format.
    pub x402_version: u64,
    /// The accepted option as the server sent it, echoed back in version 2.
    pub accepted: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvmChainInfo {
    pub chain_id: u64,
    pub name: String,
    pub rpc_url: String,
    pub near_intents_blockchain: String,
}

/// Parse x402 accepts[] for an EVM chain payment (non-Zcash).
/// Returns the first option with a chain, token contract and terms we support.
pub fn parse_evm_x402(body: &str) -> Result<EvmPaymentInfo> {
    let parsed: serde_json::Value =
        serde_json::from_str(body).map_err(|e| anyhow!("Invalid x402 JSON: {e}"))?;

    let version = match &parsed["x402Version"] {
        serde_json::Value::Null => 1,
        v => v.as_u64().unwrap_or(0),
    };
    if !matches!(version, 1 | 2) {
        return Err(anyhow!("Unsupported x402 version {}", parsed["x402Version"]));
    }

    let accepts = parsed["accepts"]
        .as_array()
        .ok_or_else(|| anyhow!("No accepts[] in x402 body"))?;

    let mut reason = anyhow!("No supported EVM chain found in x402 accepts[]");
    for accept in accepts {
        let network = accept["network"].as_str().unwrap_or_default();
        if let Some(chain) = chain_from_network(network) {
            match parse_accept(accept, network, &chain, version) {
                Ok(info) => return Ok(info),
                Err(e) => reason = e,
            }
        }
    }
    Err(reason)
}

fn parse_accept(
    accept: &serde_json::Value,
    network: &str,
    chain: &EvmChain,
    x402_version: u64,
) -> Result<EvmPaymentInfo> {
    let scheme = accept["scheme"].as_str().unwrap_or_default();
    if scheme != "exact" {
        return Err(anyhow!("Unsupported x402 scheme '{scheme}' on {}", chain.name));
    }
    let asset = accept["asset"].as_str().unwrap_or_default();
    let token = PAYMENT_TOKENS
        .iter()
        .find(|t| t.chain_id == chain.chain_id && t.contract.eq_ignore_ascii_case(asset))
        .ok_or_else(|| anyhow!("Unknown token contract '{asset}' on {}", chain.name))?;
    // Refuse here, before any ZEC is swapped for a token that cannot make the payment.
    if !token.signed_transfers {
        return Err(anyhow!("{} on {} does not support signed payments", token.symbol, chain.name));
    }
    let amount: u128 = accept["amount"]
        .as_str()
        .or_else(|| accept["maxAmountRequired"].as_str())
        .and_then(|a| a.parse().ok())
        .filter(|a| *a > 0)
        .ok_or_else(|| anyhow!("Invalid amount in x402 accepts[]"))?;
    let pay_to = accept["payTo"].as_str().unwrap_or_default();
    if !pay_to.strip_prefix("0x").is_some_and(|h| hex::decode(h).is_ok_and(|b| b.len() == 20)) {
        return Err(anyhow!("Invalid payTo address in x402 accepts[]"));
    }

    Ok(EvmPaymentInfo {
        network: network.to_string(),
        asset_contract: token.contract.to_string(),
        asset_symbol: token.symbol.to_string(),
        amount_raw: amount.to_string(),
        decimals: token.decimals,
        pay_to: pay_to.to_string(),
        chain: EvmChainInfo {
            chain_id: chain.chain_id,
            name: chain.name.to_string(),
            rpc_url: chain.rpc_url.to_string(),
            near_intents_blockchain: chain.near_intents_blockchain.to_string(),
        },
        domain_name: accept["extra"]["name"].as_str().unwrap_or("USD Coin").to_string(),
        domain_version: accept["extra"]["version"].as_str().unwrap_or("2").to_string(),
        max_timeout_seconds: accept["maxTimeoutSeconds"].as_u64().unwrap_or(30).min(MAX_VALIDITY_SECS),
        x402_version,
        accepted: accept.clone(),
    })
}

// ---------------------------------------------------------------------------
// Value in ZEC
// ---------------------------------------------------------------------------

/// Longest a signed payment stays collectable, whatever the server asks for.
const MAX_VALIDITY_SECS: u64 = 600;

/// Extra ZEC swapped so that slippage (5%) and price movement (10%) still leave enough.
const SWAP_BUFFER: f64 = 1.05 * 1.10;

/// What the payment is worth in zatoshis at the swap provider's current prices, rounded up.
/// Spending limits are set in ZEC, so this is what they are checked against.
pub fn zec_value(info: &EvmPaymentInfo, tokens: &[swap::SwapToken]) -> Result<u64> {
    let price = |token: Option<&swap::SwapToken>, name: &str| {
        token
            .and_then(|t| t.price)
            .filter(|p| p.is_finite() && *p > 0.0)
            .ok_or_else(|| anyhow!("No current price for {name}, so spending limits cannot be checked"))
    };
    let zec = price(swap::find_zec_token(tokens), "ZEC")?;
    let token = price(target_token(info, tokens).ok(), &info.asset_symbol)?;
    let amount: u128 = info.amount_raw.parse().map_err(|e| anyhow!("Invalid amount: {e}"))?;

    let zatoshis = (amount as f64 / 10f64.powi(info.decimals as i32) * token / zec * 1e8).ceil();
    // Above the 21 million ZEC supply something is wrong with the amount or a price.
    if !(1.0..=2.1e15).contains(&zatoshis) {
        return Err(anyhow!("Payment amount is out of range"));
    }
    Ok(zatoshis as u64)
}

/// ZEC to swap so that a payment worth `zec_value` can be made.
pub fn swap_input(zec_value: u64) -> u64 {
    (zec_value as f64 * SWAP_BUFFER).ceil() as u64
}

/// The payment's token in the swap provider's list.
pub fn target_token<'a>(
    info: &EvmPaymentInfo,
    tokens: &'a [swap::SwapToken],
) -> Result<&'a swap::SwapToken> {
    tokens
        .iter()
        .find(|t| {
            t.symbol.eq_ignore_ascii_case(&info.asset_symbol)
                && t.blockchain.eq_ignore_ascii_case(&info.chain.near_intents_blockchain)
        })
        .ok_or_else(|| {
            anyhow!(
                "{} on {} not found in swap tokens",
                info.asset_symbol,
                info.chain.near_intents_blockchain
            )
        })
}

// ---------------------------------------------------------------------------
// EIP-3009 authorization
// ---------------------------------------------------------------------------

/// An x402 "exact" payment for exactly the terms in an `EvmPaymentInfo`.
pub struct Authorization {
    network: String,
    accepted: Option<serde_json::Value>,
    message: serde_json::Value,
    typed_data: serde_json::Value,
    nonce: String,
}

impl Authorization {
    pub fn new(info: &EvmPaymentInfo, from: &str, now_secs: u64) -> Self {
        let nonce = format!("0x{}", hex::encode(rand::random::<[u8; 32]>()));
        let message = serde_json::json!({
            "from": from,
            "to": info.pay_to,
            "value": info.amount_raw,
            "validAfter": now_secs.saturating_sub(5).to_string(),
            "validBefore": now_secs.saturating_add(info.max_timeout_seconds).to_string(),
            "nonce": nonce,
        });
        let typed_data = serde_json::json!({
            "types": {
                "EIP712Domain": [
                    { "name": "name", "type": "string" },
                    { "name": "version", "type": "string" },
                    { "name": "chainId", "type": "uint256" },
                    { "name": "verifyingContract", "type": "address" }
                ],
                "TransferWithAuthorization": [
                    { "name": "from", "type": "address" },
                    { "name": "to", "type": "address" },
                    { "name": "value", "type": "uint256" },
                    { "name": "validAfter", "type": "uint256" },
                    { "name": "validBefore", "type": "uint256" },
                    { "name": "nonce", "type": "bytes32" }
                ]
            },
            "primaryType": "TransferWithAuthorization",
            "domain": {
                "name": info.domain_name,
                "version": info.domain_version,
                "chainId": info.chain.chain_id.to_string(),
                "verifyingContract": info.asset_contract
            },
            "message": message.clone(),
        });
        Self {
            network: info.network.clone(),
            accepted: (info.x402_version == 2).then(|| info.accepted.clone()),
            message,
            typed_data,
            nonce,
        }
    }

    /// The EIP-712 data to sign.
    pub fn typed_data(&self) -> String {
        self.typed_data.to_string()
    }

    /// Identifies the payment in the audit log.
    pub fn id(&self) -> String {
        format!("evm:{}", self.nonce)
    }

    /// Name and value of the payment header, given the hex signature without a 0x prefix.
    pub fn header(&self, signature: &str) -> (&'static str, String) {
        use base64::Engine as _;
        let payload = serde_json::json!({
            "signature": format!("0x{signature}"),
            "authorization": self.message,
        });
        let (name, body) = match &self.accepted {
            Some(accepted) => (
                "PAYMENT-SIGNATURE",
                serde_json::json!({ "x402Version": 2, "accepted": accepted, "payload": payload }),
            ),
            None => (
                "X-PAYMENT",
                serde_json::json!({
                    "x402Version": 1, "scheme": "exact", "network": self.network, "payload": payload,
                }),
            ),
        };
        (name, base64::engine::general_purpose::STANDARD.encode(body.to_string()))
    }
}

// ---------------------------------------------------------------------------
// ERC-20 balance (for sweep detection)
// ---------------------------------------------------------------------------

/// Get the balance of an ERC-20 token for an address on an EVM chain.
pub async fn get_erc20_balance(rpc_url: &str, token_contract: &str, owner: &str) -> Result<u128> {
    let owner_clean = owner.trim_start_matches("0x");
    let owner_bytes = hex::decode(owner_clean).map_err(|e| anyhow!("Invalid address: {e}"))?;

    // balanceOf(address) selector: 0x70a08231
    let mut data = vec![0x70, 0xa0, 0x82, 0x31];
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(&owner_bytes);

    let client = reqwest::Client::new();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_call",
        "params": [{
            "to": token_contract,
            "data": format!("0x{}", hex::encode(&data)),
        }, "latest"],
        "id": 1,
    });

    let resp: serde_json::Value = client
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("RPC error: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("RPC parse error: {e}"))?;

    let hex_str = resp["result"]
        .as_str()
        .ok_or_else(|| anyhow!("No result in balanceOf response"))?;

    let balance = u128::from_str_radix(hex_str.trim_start_matches("0x"), 16)
        .map_err(|e| anyhow!("Invalid balance hex: {e}"))?;

    Ok(balance)
}

/// Known token contract addresses for balance checking.
pub fn token_contract(symbol: &str, chain_id: u64) -> Option<&'static str> {
    PAYMENT_TOKENS
        .iter()
        .find(|t| t.chain_id == chain_id && t.symbol.eq_ignore_ascii_case(symbol))
        .map(|t| t.contract)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(network: &str, asset: &str, amount: &str) -> String {
        serde_json::json!({"x402Version": 1, "accepts": [{
            "scheme": "exact", "network": network, "asset": asset, "amount": amount,
            "payTo": "0x1234567890abcdef1234567890abcdef12345678", "maxTimeoutSeconds": 60,
            "extra": {"name": "USD Coin", "version": "2"},
        }]})
        .to_string()
    }

    fn tokens(zec: Option<f64>, usdc: Option<f64>) -> Vec<swap::SwapToken> {
        let token = |id: &str, symbol: &str, chain: &str, decimals, price| swap::SwapToken {
            asset_id: id.into(), symbol: symbol.into(), blockchain: chain.into(), decimals, price, icon: None,
        };
        vec![
            token("nep141:zec.omft.near", "ZEC", "zec", 8, zec),
            token("base-usdc", "USDC", "base", 6, usdc),
        ]
    }

    const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    const BSC_USDC: &str = "0x8AC76a51cc950d9822D68b83fE1Ad97B32Cd580d";

    #[test]
    fn the_contract_decides_the_token_and_its_decimals() {
        let base = parse_evm_x402(&body("eip155:8453", BASE_USDC, "10000000")).unwrap();
        assert_eq!((base.asset_symbol.as_str(), base.decimals), ("USDC", 6));
        // Ten dollars at $50 per ZEC, whatever the server calls the token.
        let renamed = body("eip155:8453", BASE_USDC, "10000000").replace("USD Coin", "WETH");
        for info in [base, parse_evm_x402(&renamed).unwrap()] {
            assert_eq!(zec_value(&info, &tokens(Some(50.0), Some(1.0))).unwrap(), 20_000_000);
        }
    }

    #[test]
    fn a_signed_payment_expires_soon_whatever_the_server_asks() {
        let long = body("eip155:8453", BASE_USDC, "1").replace(":60", ":99999999999");
        assert_eq!(parse_evm_x402(&long).unwrap().max_timeout_seconds, MAX_VALIDITY_SECS);
    }

    #[test]
    fn unsupported_terms_are_refused() {
        for (network, asset, amount) in [
            ("eip155:8453", BSC_USDC, "1"),
            ("eip155:56", BSC_USDC, "1"),
            ("eip155:84532", BASE_USDC, "1"),
            ("eip155:8453", BASE_USDC, "0"),
            ("eip155:8453", BASE_USDC, "-1"),
            ("eip155:8453", BASE_USDC, ""),
        ] {
            assert!(parse_evm_x402(&body(network, asset, amount)).is_err(), "{network} {asset} {amount}");
        }
    }

    #[test]
    fn no_value_without_both_prices() {
        let info = parse_evm_x402(&body("eip155:8453", BASE_USDC, "10000")).unwrap();
        for (zec, usdc) in [
            (None, Some(1.0)),
            (Some(50.0), None),
            (Some(0.0), Some(1.0)),
            (Some(f64::NAN), Some(1.0)),
            (Some(50.0), Some(f64::INFINITY)),
        ] {
            assert!(zec_value(&info, &tokens(zec, usdc)).is_err(), "{zec:?} {usdc:?}");
        }
        assert!(zec_value(&info, &[]).is_err());
    }

    #[test]
    fn the_authorization_carries_the_checked_terms() {
        use base64::Engine as _;
        let info = parse_evm_x402(&body("eip155:8453", BASE_USDC, "10000")).unwrap();
        let auth = Authorization::new(&info, "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266", 1_000);
        let typed: serde_json::Value = serde_json::from_str(&auth.typed_data()).unwrap();
        assert_eq!(typed["message"]["value"], "10000");
        assert_eq!(typed["message"]["to"], info.pay_to);
        assert_eq!(typed["message"]["validBefore"], "1060");
        assert_eq!(typed["domain"]["verifyingContract"], info.asset_contract);
        let v1 = body("eip155:8453", BASE_USDC, "10000");
        for (version, name) in [("1", "X-PAYMENT"), ("2", "PAYMENT-SIGNATURE")] {
            let info = parse_evm_x402(&v1.replace("\"x402Version\":1", &format!("\"x402Version\":{version}"))).unwrap();
            let auth = Authorization::new(&info, "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266", 1_000);
            let (sent_as, value) = auth.header("ab");
            assert_eq!(sent_as, name);
            let value = base64::engine::general_purpose::STANDARD.decode(value).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&value).unwrap();
            assert_eq!(value["x402Version"].to_string(), version);
            assert_eq!(value["payload"]["authorization"]["value"], "10000");
            assert_eq!(value["payload"]["signature"], "0xab");
            assert_eq!(value["accepted"]["payTo"] == info.pay_to, version == "2");
        }
        assert!(parse_evm_x402(&v1.replace("\"x402Version\":1", "\"x402Version\":3")).is_err());
    }
}
