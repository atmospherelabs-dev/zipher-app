use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::OptionalExtension;
use zcash_client_backend::proto::service::compact_tx_streamer_client::CompactTxStreamerClient;
use zcash_primitives::transaction::{TxId, TxVersion};
use zcash_protocol::consensus::{BranchId, Network, Parameters};

use super::open_cipher_conn;

const RESUBMIT_INTERVAL_SECS: i64 = 5 * 60;

#[derive(Default, Debug)]
pub struct PendingResubmitSummary {
    pub resubmitted: u32,
    pub confirmed: u32,
    pub expired: u32,
    pub needs_review: u32,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

fn txid_display(txid: &[u8]) -> String {
    let mut display = txid.to_vec();
    display.reverse();
    hex::encode(display)
}

fn ensure_pending_table(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS zipher_pending_txs (
            txid BLOB PRIMARY KEY,
            txid_hex TEXT NOT NULL UNIQUE,
            raw_tx BLOB NOT NULL,
            target_height INTEGER NOT NULL,
            expiry_height INTEGER,
            last_resubmit_at INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL
        )",
    )?;
    Ok(())
}

pub fn record_broadcast(
    db_data_path: &Path,
    db_cipher_key: &Option<String>,
    txid: TxId,
    raw_tx: &[u8],
) -> Result<()> {
    let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
    ensure_pending_table(&conn)?;

    let txid_bytes = txid.as_ref().to_vec();
    let txid_hex = txid_display(&txid_bytes);
    let latest_height = conn
        .query_row("SELECT COALESCE(MAX(height), 0) FROM blocks", [], |row| {
            row.get::<_, u32>(0)
        })
        .unwrap_or(0);
    let expiry_height: Option<u32> = conn
        .query_row(
            "SELECT expiry_height FROM transactions WHERE txid = ?",
            rusqlite::params![txid_bytes],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let now = now_secs();

    conn.execute(
        "INSERT OR REPLACE INTO zipher_pending_txs
            (txid, txid_hex, raw_tx, target_height, expiry_height, last_resubmit_at, created_at)
         VALUES (?, ?, ?, ?, ?, 0, ?)",
        rusqlite::params![
            txid.as_ref().to_vec(),
            txid_hex,
            raw_tx,
            latest_height.saturating_add(1),
            expiry_height,
            now
        ],
    )?;
    Ok(())
}

pub async fn resubmit_unmined(
    db_data_path: &Path,
    db_cipher_key: &Option<String>,
    params: &Network,
    lwd: &mut CompactTxStreamerClient<tonic::transport::Channel>,
    latest_height: u32,
) -> Result<PendingResubmitSummary> {
    let generation = {
        let guard = crate::ENGINE.lock().await;
        let engine = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Wallet closed before pending reconciliation"))?;
        if engine.db_data_path != db_data_path || engine.params != *params {
            anyhow::bail!("Wallet changed before pending reconciliation");
        }
        engine.generation
    };
    let pending = {
        let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
        ensure_pending_table(&conn)?;

        let mut stmt = conn.prepare(
            "SELECT p.txid, p.txid_hex, p.raw_tx, p.expiry_height, p.last_resubmit_at,
                    t.mined_height
             FROM zipher_pending_txs p
             LEFT JOIN transactions t ON t.txid = p.txid",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Option<u32>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<u32>>(5)?,
            ))
        })?;

        let mut pending = Vec::new();
        for row in rows {
            pending.push(row?);
        }
        pending
    };

    let mut summary = PendingResubmitSummary::default();
    let now = now_secs();

    for (txid, txid_hex, raw_tx, expiry_height, last_resubmit_at, mined_height) in pending {
        if mined_height.is_some() {
            let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
            conn.execute(
                "DELETE FROM zipher_pending_txs WHERE txid = ?",
                rusqlite::params![&txid],
            )?;
            summary.confirmed += 1;
            crate::sync::emit_transaction_event(txid_hex, "confirmed");
            continue;
        }

        if matches!(expiry_height, Some(expiry) if expiry > 0 && expiry < latest_height) {
            let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
            conn.execute(
                "DELETE FROM zipher_pending_txs WHERE txid = ?",
                rusqlite::params![&txid],
            )?;
            summary.expired += 1;
            crate::sync::emit_transaction_event(txid_hex, "expired");
            continue;
        }

        if now.saturating_sub(last_resubmit_at) < RESUBMIT_INTERVAL_SECS {
            continue;
        }

        let resp = match super::network_upgrade::submit_transaction_with_generation(
            lwd,
            params,
            raw_tx,
            latest_height,
            Some(generation),
        )
        .await
        {
            Ok(response) => response,
            Err(error) if is_review_refusal(&error) => {
                // A branch or expiry refusal does not prove this transaction
                // failed: an earlier submission may have mined beyond this
                // wallet's scan. Keep its bytes and reservations until sync
                // reconciles the actual chain. Never create a replacement.
                summary.needs_review += 1;
                crate::sync::emit_transaction_event(txid_hex, "needs_review");
                continue;
            }
            Err(error) => return Err(error.context("Rebroadcast pending transaction")),
        };

        if resp.error_code == 0 {
            let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
            conn.execute(
                "UPDATE zipher_pending_txs SET last_resubmit_at = ? WHERE txid = ?",
                rusqlite::params![now, &txid],
            )?;
            summary.resubmitted += 1;
            crate::sync::emit_transaction_event(txid_hex, "pending");
        } else {
            tracing::debug!(
                "[pending] resubmit rejected for {}: {} (code {})",
                txid_hex,
                resp.error_message,
                resp.error_code
            );
        }
    }

    Ok(summary)
}

/// Blocks the wallet must have fully scanned past a branch's last height
/// before it treats a transaction signed for that branch as unminable. This
/// is zcashd's maximum reorg depth, the same bound the wallet uses for pruning.
const BRANCH_END_REORG_MARGIN: u32 = 100;

/// The consensus branch a transaction was signed for, when its encoding
/// carries one. Only v5 and later transactions put the branch ID in the
/// header (ZIP 225/229); earlier versions commit to it only in the sighash, so
/// their branch cannot be read back and `None` is returned.
fn signed_branch(raw: &[u8]) -> Option<BranchId> {
    match TxVersion::read(raw).ok()? {
        TxVersion::V5 | TxVersion::V6 => {
            // header (4) | nVersionGroupId (4) | nConsensusBranchId (4)
            let bytes: [u8; 4] = raw.get(8..12)?.try_into().ok()?;
            BranchId::try_from(u32::from_le_bytes(bytes)).ok()
        }
        _ => None,
    }
}

/// The expiry an unmined transaction effectively has under consensus: a
/// transaction is only valid in blocks of the branch it was signed for, so it
/// can never be mined after that branch's epoch ends, whatever its encoded
/// `nExpiryHeight` says (and even when that is 0, "never expires"). Returns
/// the capped expiry when it is earlier than the stored one, which is the same
/// rule `network_upgrade::cap_expiry` applies to every new send.
fn branch_capped_expiry<P: Parameters>(
    params: &P,
    raw: &[u8],
    stored_expiry: Option<u32>,
) -> Option<u32> {
    let branch = signed_branch(raw)?;
    let (_, end) = branch.height_bounds(params)?;
    let last = u32::from(end?).checked_sub(1)?;
    match stored_expiry {
        Some(expiry) if expiry != 0 && expiry <= last => None,
        _ => Some(last),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RetiredTransaction {
    pub txid_hex: String,
    pub expiry_height: u32,
}

/// Retires unmined transactions that can no longer be mined because the
/// consensus branch they were signed for has ended.
///
/// Builds 742/743 signed sends for the NU6.3 branch after NU7 had activated.
/// The network rejected them, but their ZIP 318 rolling expiry lay weeks
/// ahead, so the wallet kept them as unexpired: shown as "Sending", with the
/// spent notes reserved and excluded from the spendable balance.
///
/// Such a transaction's stored expiry is lowered to the last height of its
/// branch (the same cap new sends get). The wallet's own expiry rules then do
/// the rest: `v_transactions.expired_unmined` becomes true and the notes it
/// spent become spendable again. History is kept; nothing is deleted except
/// the engine's rebroadcast copy, which could only be refused.
///
/// A transaction is retired only once the wallet has fully scanned
/// `BRANCH_END_REORG_MARGIN` blocks past that last height. Every block in
/// which it could have been mined has then been scanned, and a reorg deep
/// enough to reopen that range is beyond what the network allows.
pub fn retire_unminable(
    db_data_path: &Path,
    db_cipher_key: &Option<String>,
    params: &Network,
    fully_scanned_height: u32,
) -> Result<Vec<RetiredTransaction>> {
    let conn = open_cipher_conn(db_data_path, db_cipher_key)?;
    retire_unminable_in(&conn, params, fully_scanned_height)
}

fn retire_unminable_in<P: Parameters>(
    conn: &rusqlite::Connection,
    params: &P,
    fully_scanned_height: u32,
) -> Result<Vec<RetiredTransaction>> {
    ensure_pending_table(conn)?;
    let candidates = {
        let mut stmt = conn.prepare(
            "SELECT txid, raw, expiry_height FROM transactions
             WHERE mined_height IS NULL AND raw IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Option<u32>>(2)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let mut retired = Vec::new();
    for (txid, raw, stored_expiry) in candidates {
        let Some(last) = branch_capped_expiry(params, &raw, stored_expiry) else {
            continue;
        };
        if fully_scanned_height < last.saturating_add(BRANCH_END_REORG_MARGIN) {
            continue;
        }
        let updated = conn.execute(
            "UPDATE transactions SET expiry_height = ?
             WHERE txid = ? AND mined_height IS NULL",
            rusqlite::params![last, &txid],
        )?;
        if updated == 0 {
            continue;
        }
        conn.execute(
            "DELETE FROM zipher_pending_txs WHERE txid = ?",
            rusqlite::params![&txid],
        )?;
        retired.push(RetiredTransaction {
            txid_hex: txid_display(&txid),
            expiry_height: last,
        });
    }
    Ok(retired)
}

fn is_review_refusal(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.starts_with("NETWORK_UPGRADE_") || message.starts_with("TRANSACTION_EXPIRED:")
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};

    fn nu7_activation(params: &Network) -> u32 {
        u32::from(params.activation_height(NetworkUpgrade::Nu7).unwrap())
    }

    fn signed_tx(branch: BranchId, expiry: u32) -> Vec<u8> {
        let tx = zcash_primitives::transaction::TransactionData::<
            zcash_primitives::transaction::Authorized,
        >::from_parts_v6(
            branch,
            0,
            BlockHeight::from_u32(expiry),
            None,
            None,
            None,
            None,
        )
        .freeze()
        .unwrap();
        let mut raw = Vec::new();
        tx.write(&mut raw).unwrap();
        raw
    }

    #[test]
    fn expiry_is_capped_at_the_end_of_the_signing_branch() {
        let params = Network::MainNetwork;
        let nu7 = nu7_activation(&params);
        let old = BranchId::for_height(&params, BlockHeight::from_u32(nu7 - 1));
        let new = BranchId::for_height(&params, BlockHeight::from_u32(nu7));
        assert_ne!(old, new);

        // Build 742/743 shape: NU6.3 branch, ZIP 318 rolling expiry weeks
        // past NU7 activation.
        let zip318 = zcash_protocol::zip318::expiry_height(
            &zcash_protocol::zip318::BlockSpacing::for_network(&params),
            BlockHeight::from_u32(nu7 + 56_000),
        );
        let raw = signed_tx(old, u32::from(zip318));
        assert_eq!(signed_branch(&raw), Some(old));
        assert_eq!(
            branch_capped_expiry(&params, &raw, Some(u32::from(zip318))),
            Some(nu7 - 1)
        );
        // "Never expires" and unknown expiry are capped too.
        assert_eq!(branch_capped_expiry(&params, &raw, Some(0)), Some(nu7 - 1));
        assert_eq!(branch_capped_expiry(&params, &raw, None), Some(nu7 - 1));
        // An expiry already inside the branch is left alone.
        assert_eq!(branch_capped_expiry(&params, &raw, Some(nu7 - 40)), None);

        // The current branch has no end yet: nothing to cap.
        let current = signed_tx(new, nu7 + 500);
        assert_eq!(branch_capped_expiry(&params, &current, Some(nu7 + 500)), None);

        // Encodings without a header branch ID are never guessed at.
        assert_eq!(signed_branch(&[0x04, 0, 0, 0x80, 0, 0, 0, 0]), None);
        assert_eq!(signed_branch(&[]), None);
    }

    /// A wallet DB like the reporter's: an Orchard note spent by an unmined
    /// NU6.3-branch send whose encoded expiry is still in the future.
    struct DeadSendWallet {
        _dir: tempfile::TempDir,
        db: zcash_client_sqlite::WalletDb<rusqlite::Connection, Network, zcash_client_sqlite::util::SystemClock, rand::rngs::OsRng>,
        conn: rusqlite::Connection,
        params: Network,
        nu7: u32,
        tip: u32,
        dead_txid: Vec<u8>,
        note_value: u64,
    }

    fn dead_send_wallet() -> DeadSendWallet {
        use secrecy::SecretVec;
        use zcash_client_backend::data_api::{chain::ChainState, AccountBirthday, WalletWrite};
        use zcash_primitives::block::BlockHash;

        let dir = tempfile::tempdir().unwrap();
        let params = Network::TestNetwork;
        let path = dir.path().join("wallet.db");
        let key = Some("disposable-dead-send-test".to_string());
        let mut db = crate::open_wallet_db(&path, params, &key).unwrap();
        zcash_client_sqlite::wallet::init::init_wallet_db(&mut db, None).unwrap();

        let nu7 = nu7_activation(&params);
        let birthday = nu7 + 1_000;
        let tip = birthday + 200;
        let state = ChainState::empty(BlockHeight::from_u32(birthday), BlockHash([0; 32]));
        db.create_account(
            "test",
            &SecretVec::new(vec![42; 32]),
            &AccountBirthday::from_parts(state, None),
            None,
        )
        .unwrap();
        db.update_chain_tip(BlockHeight::from_u32(tip)).unwrap();

        let conn = open_cipher_conn(&path, &key).unwrap();
        conn.execute(
            "INSERT INTO blocks (height, hash, time, sapling_tree, sapling_commitment_tree_size,
                                 orchard_commitment_tree_size, ironwood_commitment_tree_size)
             VALUES (?, ?, 0, x'00', 0, 1, 0)",
            rusqlite::params![tip, vec![7u8; 32]],
        )
        .unwrap();
        // Funding transaction, mined.
        conn.execute(
            "INSERT INTO transactions (id_tx, txid, mined_height, min_observed_height)
             VALUES (1, ?, ?, ?)",
            rusqlite::params![vec![1u8; 32], birthday + 1, birthday + 1],
        )
        .unwrap();
        let note_value = 150_010_000u64;
        conn.execute(
            "INSERT INTO orchard_received_notes
                (id, transaction_id, action_index, account_id, diversifier, value,
                 rho, rseed, nf, is_change, commitment_tree_position)
             VALUES (1, 1, 0, (SELECT id FROM accounts), ?, ?, ?, ?, ?, 0, 0)",
            rusqlite::params![vec![0u8; 11], note_value, vec![3u8; 32], vec![4u8; 32], vec![5u8; 32]],
        )
        .unwrap();
        // The dead send: signed for the pre-NU7 branch, ZIP 318 expiry far ahead.
        let old = BranchId::for_height(&params, BlockHeight::from_u32(nu7 - 1));
        let far_expiry = tip + 30_000;
        let dead_txid = vec![2u8; 32];
        conn.execute(
            "INSERT INTO transactions
                (id_tx, txid, created, expiry_height, raw, fee, target_height, min_observed_height)
             VALUES (2, ?, '2026-11-22 15:04:05.000000000+00:00', ?, ?, 10000, ?, ?)",
            rusqlite::params![dead_txid, far_expiry, signed_tx(old, far_expiry), birthday + 50, birthday + 50],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchard_received_note_spends (orchard_received_note_id, transaction_id)
             VALUES (1, 2)",
            [],
        )
        .unwrap();
        ensure_pending_table(&conn).unwrap();
        conn.execute(
            "INSERT INTO zipher_pending_txs (txid, txid_hex, raw_tx, target_height, expiry_height, created_at)
             VALUES (?, 'dead', x'00', ?, ?, 0)",
            rusqlite::params![dead_txid, birthday + 50, far_expiry],
        )
        .unwrap();

        DeadSendWallet { _dir: dir, db, conn, params, nu7, tip, dead_txid, note_value }
    }

    fn total_balance(
        db: &zcash_client_sqlite::WalletDb<rusqlite::Connection, Network, zcash_client_sqlite::util::SystemClock, rand::rngs::OsRng>,
    ) -> u64 {
        use zcash_client_backend::data_api::{wallet::ConfirmationsPolicy, WalletRead};
        let summary = db
            .get_wallet_summary(ConfirmationsPolicy::MIN)
            .unwrap()
            .expect("wallet summary");
        summary
            .account_balances()
            .values()
            .map(|b| u64::from(b.total()))
            .sum()
    }

    fn dead_row(conn: &rusqlite::Connection, txid: &[u8]) -> (i64, bool, i64) {
        conn.query_row(
            "SELECT COALESCE(v.mined_height, 0), COALESCE(v.expired_unmined, 0), t.expiry_height
             FROM v_transactions v JOIN transactions t ON t.txid = v.txid
             WHERE v.txid = ?",
            rusqlite::params![txid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    #[test]
    fn unminable_send_is_retired_and_its_notes_released() {
        let w = dead_send_wallet();

        // Before: pending forever, note reserved.
        let (height, expired, _) = dead_row(&w.conn, &w.dead_txid);
        assert_eq!((height, expired), (0, false));
        assert_eq!(total_balance(&w.db), 0);

        // Not yet: the wallet has not scanned far enough past the branch end.
        let last = w.nu7 - 1;
        assert!(retire_unminable_in(&w.conn, &w.params, last + BRANCH_END_REORG_MARGIN - 1)
            .unwrap()
            .is_empty());
        assert!(!dead_row(&w.conn, &w.dead_txid).1);

        let retired = retire_unminable_in(&w.conn, &w.params, w.tip).unwrap();
        assert_eq!(
            retired,
            vec![RetiredTransaction { txid_hex: txid_display(&w.dead_txid), expiry_height: last }]
        );

        // After: shown as expired (not pending), history kept, note spendable
        // again, rebroadcast copy gone.
        let (height, expired, expiry) = dead_row(&w.conn, &w.dead_txid);
        assert_eq!((height, expired, expiry), (0, true, i64::from(last)));
        assert_eq!(total_balance(&w.db), w.note_value);
        let pending: i64 = w
            .conn
            .query_row("SELECT COUNT(*) FROM zipher_pending_txs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending, 0);

        // Idempotent.
        assert!(retire_unminable_in(&w.conn, &w.params, w.tip).unwrap().is_empty());

        // History keeps the send's own date rather than "now".
        let txs = crate::query::read_transactions_for_test(&w.conn);
        let dead = txs
            .iter()
            .find(|t| t.txid == txid_display(&w.dead_txid))
            .expect("dead send stays in history");
        assert!(dead.expired_unmined);
        assert_eq!(dead.height, 0);
        assert_eq!(dead.timestamp, 1_795_359_845);
    }

    #[test]
    fn current_branch_and_mined_transactions_are_untouched() {
        let w = dead_send_wallet();
        let new = BranchId::for_height(&w.params, BlockHeight::from_u32(w.nu7));
        let expiry = w.tip + 40;
        w.conn
            .execute(
                "INSERT INTO transactions
                    (id_tx, txid, expiry_height, raw, target_height, min_observed_height)
                 VALUES (3, ?, ?, ?, ?, ?)",
                rusqlite::params![vec![9u8; 32], expiry, signed_tx(new, expiry), w.tip, w.tip],
            )
            .unwrap();
        // The dead send mined after all (e.g. seen by a later scan): keep it.
        w.conn
            .execute(
                "UPDATE transactions SET mined_height = ? WHERE txid = ?",
                rusqlite::params![w.tip, &w.dead_txid],
            )
            .unwrap();
        assert!(retire_unminable_in(&w.conn, &w.params, w.tip).unwrap().is_empty());
        let current: u32 = w
            .conn
            .query_row(
                "SELECT expiry_height FROM transactions WHERE id_tx = 3",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(current, expiry);
    }

    #[test]
    fn transient_server_failures_are_not_reported_as_payment_failure() {
        assert!(!is_review_refusal(&anyhow::anyhow!(
            "submission server unavailable"
        )));
        assert!(is_review_refusal(&anyhow::anyhow!(
            "NETWORK_UPGRADE_REVIEW: signed for an old branch"
        )));
        assert!(is_review_refusal(&anyhow::anyhow!(
            "TRANSACTION_EXPIRED: review required"
        )));
    }
}
