use anyhow::Result;

use zcash_client_backend::data_api::wallet::ConfirmationsPolicy;
use zcash_client_backend::data_api::{Account, WalletRead, WalletWrite};
use zcash_keys::keys::UnifiedAddressRequest;
use zcash_protocol::consensus::NetworkType;

use crate::types::{AddressInfo, EngineTransactionRecord, WalletBalance};

use super::{open_cipher_conn, open_wallet_db, ENGINE};

fn network_type(params: &zcash_protocol::consensus::Network) -> NetworkType {
    match params {
        zcash_protocol::consensus::Network::MainNetwork => NetworkType::Main,
        zcash_protocol::consensus::Network::TestNetwork => NetworkType::Test,
    }
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

pub async fn get_addresses() -> Result<Vec<AddressInfo>> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let account_id = account_ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("No accounts"))?;

    let request = UnifiedAddressRequest::AllAvailableKeys;

    let address = db
        .get_last_generated_address_matching(*account_id, request)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    match address {
        Some(ua) => {
            let encoded = ua.encode(&engine.params);
            Ok(vec![AddressInfo {
                address: encoded,
                has_transparent: ua.transparent().is_some(),
                has_sapling: ua.sapling().is_some(),
                has_orchard: ua.has_orchard(),
            }])
        }
        None => Ok(vec![]),
    }
}

/// A fresh shielded-only unified address for receiving.
///
/// Each call derives and records the next diversified address of the first
/// account, with Orchard and Sapling receivers and no transparent receiver.
/// All diversified addresses share the account's viewing key, so funds sent
/// to any earlier address are still found by sync; handing out a new one
/// each time only stops senders from linking payments to each other.
pub async fn next_shielded_address() -> Result<AddressInfo> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let mut db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let account_id = *account_ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("No accounts"))?;

    let (ua, _) = db
        .get_next_available_address(account_id, UnifiedAddressRequest::SHIELDED)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?
        .ok_or_else(|| anyhow::anyhow!("No shielded address available"))?;

    if ua.transparent().is_some() {
        // SHIELDED never asks for one; refuse rather than hand out a t-receiver.
        anyhow::bail!("Generated address unexpectedly has a transparent receiver");
    }

    Ok(AddressInfo {
        address: ua.encode(&engine.params),
        has_transparent: false,
        has_sapling: ua.sapling().is_some(),
        has_orchard: ua.has_orchard(),
    })
}

pub async fn get_transparent_addresses() -> Result<Vec<String>> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let account_id = account_ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("No accounts"))?;

    let request = UnifiedAddressRequest::AllAvailableKeys;

    let address = db
        .get_last_generated_address_matching(*account_id, request)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    match address {
        Some(ua) => {
            if let Some(taddr) = ua.transparent() {
                let net = network_type(&engine.params);
                let encoded = taddr.to_zcash_address(net).encode();
                Ok(vec![encoded])
            } else {
                Ok(vec![])
            }
        }
        None => Ok(vec![]),
    }
}

// ---------------------------------------------------------------------------
// Balance
// ---------------------------------------------------------------------------

/// Money on its way: incoming funds and change, neither spendable yet. Right
/// after a payment the change can be the whole wallet.
fn pending(b: &zcash_client_backend::data_api::Balance) -> u64 {
    u64::from(b.value_pending_spendability()) + u64::from(b.change_pending_confirmation())
}

pub async fn get_wallet_balance() -> Result<WalletBalance> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    // catch_unwind guards against a known zcash_client_sqlite panic in
    // subtree_scan_progress on freshly created wallets with no scanned blocks.
    let summary = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.get_wallet_summary(ConfirmationsPolicy::MIN)
    }))
    .map_err(|_| anyhow::anyhow!("wallet summary not yet available (scan progress panic)"))?
    .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    // IMPORTANT: do NOT silently return all-zero balances here. Returning
    // `Ok(WalletBalance::default())` from any of these "no data yet" branches
    // causes the mobile UI to overwrite a known-good balance with 0 — which
    // looks to a user mid-send like their funds disappeared. Surface them as
    // explicit errors so Dart `updateBalance` can preserve the last balance.
    let summary = summary
        .ok_or_else(|| anyhow::anyhow!("wallet summary not yet available (sync in progress)"))?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let account_id = account_ids
        .first()
        .ok_or_else(|| anyhow::anyhow!("wallet has no accounts"))?;

    let ab = summary.account_balances().get(account_id).ok_or_else(|| {
        anyhow::anyhow!("account balance entry missing for account {:?}", account_id)
    })?;

    Ok(WalletBalance {
        transparent: u64::from(ab.unshielded_balance().spendable_value()),
        sapling: u64::from(ab.sapling_balance().spendable_value()),
        orchard: u64::from(ab.orchard_balance().spendable_value()),
        ironwood: u64::from(ab.ironwood_balance().spendable_value()),
        unconfirmed_sapling: pending(ab.sapling_balance()),
        unconfirmed_orchard: pending(ab.orchard_balance()),
        unconfirmed_ironwood: pending(ab.ironwood_balance()),
        unconfirmed_transparent: pending(&ab.unshielded_balance()),
        total_transparent: u64::from(ab.unshielded_balance().total()),
        total_sapling: u64::from(ab.sapling_balance().total()),
        total_orchard: u64::from(ab.orchard_balance().total()),
        total_ironwood: u64::from(ab.ironwood_balance().total()),
    })
}

// ---------------------------------------------------------------------------
// Misc queries
// ---------------------------------------------------------------------------

pub async fn get_birthday() -> Result<u32> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;
    Ok(u32::from(engine.birthday))
}

pub async fn get_synced_height() -> Result<u32> {
    let progress = super::sync::get_progress().await;
    if progress.is_syncing && progress.synced_height > 0 {
        return Ok(progress.synced_height);
    }

    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let summary = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.get_wallet_summary(ConfirmationsPolicy::default())
    }))
    .ok()
    .and_then(|r| r.ok())
    .flatten();

    if let Some(s) = summary {
        Ok(u32::from(s.fully_scanned_height()))
    } else {
        Ok(u32::from(engine.birthday))
    }
}

pub async fn has_spending_key() -> Result<bool> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let Some(account_id) = account_ids.first() else {
        return Ok(false);
    };

    let account = db
        .get_account(*account_id)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    match account {
        Some(acct) => Ok(acct.source().key_derivation().is_some()),
        None => Ok(false),
    }
}

// ---------------------------------------------------------------------------
// Transaction history
// ---------------------------------------------------------------------------

pub async fn get_transactions() -> Result<Vec<EngineTransactionRecord>> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let conn = open_cipher_conn(&engine.db_data_path, &engine.db_cipher_key)?;

    read_transactions(&conn)
}

#[cfg(test)]
pub(crate) fn read_transactions_for_test(
    conn: &rusqlite::Connection,
) -> Vec<EngineTransactionRecord> {
    read_transactions(conn).unwrap()
}

fn read_transactions(conn: &rusqlite::Connection) -> Result<Vec<EngineTransactionRecord>> {

    // Ordering rationale:
    // 1. Active pending transactions (mined_height IS NULL, not expired)
    //    go to the top — these are sends the user just made / incoming
    //    mempool receives the wallet just saw.
    // 2. Mined transactions in reverse-chronological order beneath them.
    // 3. Expired-unmined transactions sink to the bottom: they aren't
    //    coming back, but we keep them visible for the user's records.
    //
    // An unmined transaction has no block time. Use the time this wallet
    // created it, so an old pending or expired send keeps its own date
    // instead of moving to "now" on every read. Only when neither is known
    // (an unmined incoming transaction) does it fall back to the current time.
    let mut stmt = conn.prepare(
        "SELECT
            v.txid,
            COALESCE(v.mined_height, 0) AS height,
            COALESCE(
                v.block_time,
                CAST(strftime('%s', t.created) AS INTEGER),
                CAST(strftime('%s', 'now') AS INTEGER)
            ) AS block_time,
            COALESCE(v.account_balance_delta, 0) AS delta,
            v.fee_paid,
            COALESCE(v.sent_note_count, 0) AS sent_note_count,
            COALESCE(v.received_note_count, 0) AS received_note_count,
            COALESCE(v.has_change, 0) AS has_change,
            COALESCE(v.is_shielding, 0) AS is_shielding,
            COALESCE(v.expired_unmined, 0) AS expired_unmined
        FROM v_transactions v
        LEFT JOIN transactions t ON t.txid = v.txid
        ORDER BY
            CASE
                WHEN v.mined_height IS NULL AND COALESCE(v.expired_unmined, 0) = 0 THEN 2
                WHEN v.mined_height IS NOT NULL THEN 1
                ELSE 0
            END DESC,
            v.mined_height DESC,
            v.tx_index DESC",
    )?;

    let rows = stmt.query_map([], |row| {
        let txid_bytes: Vec<u8> = row.get(0)?;
        let height: u32 = row.get(1)?;
        let block_time: u32 = row.get(2)?;
        let delta: i64 = row.get(3)?;
        let fee_paid: Option<i64> = row.get(4)?;
        let sent_count: i64 = row.get(5)?;
        let received_count: i64 = row.get(6)?;
        let has_change: bool = row.get(7)?;
        let is_shielding: bool = row.get(8)?;
        let expired: bool = row.get(9)?;

        let mut txid_display = txid_bytes.clone();
        txid_display.reverse();
        let txid_hex = hex::encode(&txid_display);

        let kind = if is_shielding {
            "shielding"
        } else if sent_count > 0 && received_count > 0 && fee_paid.is_some()
            && delta.abs() == fee_paid.unwrap().abs()
        {
            "migration"
        } else if sent_count == 0 && received_count == 0 && has_change && fee_paid.is_some() {
            // Only change came back: the wallet merged its own notes.
            "combine"
        } else if sent_count > 0 && has_change {
            "sent"
        } else if received_count > 0 && sent_count == 0 {
            "received"
        } else if sent_count > 0 {
            "sent"
        } else if delta < 0 || fee_paid.is_some() {
            "sent"
        } else {
            "unknown"
        };

        tracing::trace!(
            "[TX] txid={} h={} delta={} fee={:?} sent={} recv={} expired={} kind={}",
            &txid_hex[..12],
            height,
            delta,
            fee_paid,
            sent_count,
            received_count,
            expired,
            kind
        );

        Ok(EngineTransactionRecord {
            txid: txid_hex,
            height,
            timestamp: block_time,
            value: delta,
            kind: kind.to_string(),
            fee: fee_paid.map(|f| f as u64),
            memo: None,
            expired_unmined: expired,
        })
    })?;

    let mut txs = Vec::new();
    let mut seen_txids = std::collections::HashSet::new();
    for row in rows {
        let tx = row?;
        if seen_txids.insert(tx.txid.clone()) {
            txs.push(tx);
        } else {
            tracing::info!("[TX] skipping duplicate txid={}", tx.txid);
        }
    }

    let mut memos_found = 0u32;
    for tx in &mut txs {
        let mut txid_bytes = hex::decode(&tx.txid).unwrap_or_default();
        txid_bytes.reverse();
        let memo: Option<Vec<u8>> = conn
            .query_row(
                "SELECT memo FROM v_tx_outputs
                 WHERE txid = ? AND memo IS NOT NULL AND memo != X'F6'
                 LIMIT 1",
                rusqlite::params![txid_bytes],
                |row| row.get(0),
            )
            .ok();
        if let Some(memo_bytes) = memo {
            if let Ok(memo_obj) = zcash_protocol::memo::MemoBytes::from_bytes(&memo_bytes) {
                match zcash_protocol::memo::Memo::try_from(memo_obj) {
                    Ok(zcash_protocol::memo::Memo::Text(t)) => {
                        let text = String::from(t);
                        // Memos are private, untrusted UTF-8. Never log their
                        // plaintext or truncate them at arbitrary byte offsets.
                        tracing::debug!("[TX] text memo loaded ({} bytes)", text.len());
                        tx.memo = Some(text);
                        memos_found += 1;
                    }
                    Ok(zcash_protocol::memo::Memo::Empty) => {}
                    Ok(other) => {
                        tracing::info!(
                            "[TX] non-text memo for {}: {:?}",
                            &tx.txid[..12],
                            std::mem::discriminant(&other)
                        );
                    }
                    Err(e) => {
                        tracing::warn!("[TX] memo decode error for {}: {:?}", &tx.txid[..12], e);
                    }
                }
            }
        }
    }
    tracing::info!(
        "[TX] loaded {} transactions, {} with memos",
        txs.len(),
        memos_found
    );

    Ok(txs)
}

pub async fn export_ufvk() -> Result<Option<String>> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let Some(account_id) = account_ids.first() else {
        return Ok(None);
    };

    let account = db
        .get_account(*account_id)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    match account {
        Some(acct) => {
            acct.ufvk()
                .map(|k| k.encode(&engine.params))
                .transpose()
                .map_err(|e| anyhow::anyhow!("Encode UFVK: {e}"))
        }
        None => Ok(None),
    }
}

pub async fn export_uivk() -> Result<Option<String>> {
    let guard = ENGINE.lock().await;
    let engine = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Engine not initialized"))?;

    let db = open_wallet_db(&engine.db_data_path, engine.params, &engine.db_cipher_key)?;

    let account_ids = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    let Some(account_id) = account_ids.first() else {
        return Ok(None);
    };

    let account = db
        .get_account(*account_id)
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    match account {
        Some(acct) => {
            let uivk = acct
                .ufvk()
                .map(|k| k.to_unified_incoming_viewing_key().encode(&engine.params))
                .transpose()
                .map_err(|e| anyhow::anyhow!("Encode UIVK: {e}"))?;
            Ok(uivk)
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod transaction_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Logs(Arc<Mutex<String>>);
    impl tracing::Subscriber for Logs {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool { true }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Visitor<'a>(&'a mut String);
            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{value:?}"));
                }
            }
            event.record(&mut Visitor(&mut self.0.lock().unwrap()));
        }
    }

    #[test]
    fn incoming_unicode_memo_loads_without_plaintext_logs() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE v_transactions (
            txid BLOB, mined_height INTEGER, block_time INTEGER, account_balance_delta INTEGER,
            fee_paid INTEGER, sent_note_count INTEGER, received_note_count INTEGER,
            has_change INTEGER, is_shielding INTEGER, expired_unmined INTEGER, tx_index INTEGER);
            CREATE TABLE transactions (txid BLOB, created TEXT);
            CREATE TABLE v_tx_outputs (txid BLOB, memo BLOB);").unwrap();
        let txid = vec![1u8; 32];
        let memo = format!("{}🛡️ private message", "a".repeat(39));
        conn.execute("INSERT INTO v_transactions VALUES (?1, 1, 1, 10000, NULL, 0, 1, 0, 0, 0, 0)",
            rusqlite::params![txid]).unwrap();
        conn.execute("INSERT INTO v_tx_outputs VALUES (?1, ?2)",
            rusqlite::params![txid, memo.as_bytes()]).unwrap();
        let logs = Logs(Arc::new(Mutex::new(String::new())));
        let txs = tracing::subscriber::with_default(logs.clone(), || read_transactions(&conn).unwrap());
        assert_eq!(txs[0].memo.as_deref(), Some(memo.as_str()));
        let output = logs.0.lock().unwrap();
        assert!(!output.contains(&"a".repeat(39)));
        assert!(!output.contains("private message"));
    }
}

#[cfg(test)]
mod balance_tests {
    use super::pending;
    use zcash_client_backend::data_api::Balance;
    use zcash_protocol::value::Zatoshis;

    #[test]
    fn change_counts_as_pending() {
        let mut b = Balance::ZERO;
        b.add_spendable_value(Zatoshis::const_from_u64(7)).unwrap();
        b.add_pending_change_value(Zatoshis::const_from_u64(148_000)).unwrap();
        b.add_pending_spendable_value(Zatoshis::const_from_u64(2_000)).unwrap();
        assert_eq!(pending(&b), 150_000);
        assert_eq!(pending(&b) + u64::from(b.spendable_value()), u64::from(b.total()));
    }
}
