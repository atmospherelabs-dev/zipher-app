use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;

// ---------------------------------------------------------------------------
// Audit log entry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub timestamp: String,
    pub action: String,
    pub address: Option<String>,
    pub amount: Option<u64>,
    pub fee: Option<u64>,
    pub context_id: Option<String>,
    pub txid: Option<String>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Database helpers
// ---------------------------------------------------------------------------

fn audit_db_path(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("audit.sqlite")
}

fn open_audit_db(data_dir: &str) -> Result<Connection> {
    let path = audit_db_path(data_dir);
    // It lists every payment. SQLite gives its side files the same mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&path)?;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let conn = Connection::open(&path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 5000;
         CREATE TABLE IF NOT EXISTS audit_log (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
             action     TEXT NOT NULL,
             address    TEXT,
             amount     INTEGER,
             fee        INTEGER,
             context_id TEXT,
             txid       TEXT,
             error      TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_log(timestamp);
         CREATE TABLE IF NOT EXISTS spend_reservations (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
             address TEXT NOT NULL, amount INTEGER NOT NULL, fee INTEGER NOT NULL,
             context_id TEXT, txid TEXT
         );",
    )?;
    // Added later: what the spend pays for, so one invoice is paid once.
    let has_reference: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('spend_reservations') WHERE name='reference')",
        [], |r| r.get(0))?;
    if !has_reference {
        if let Err(e) = conn.execute("ALTER TABLE spend_reservations ADD COLUMN reference TEXT", []) {
            // Another process may have added it in between.
            anyhow::ensure!(e.to_string().contains("duplicate column"), e);
        }
    }
    Ok(conn)
}

// ---------------------------------------------------------------------------
// Write
// ---------------------------------------------------------------------------

pub fn log_event(
    data_dir: &str,
    action: &str,
    address: Option<&str>,
    amount: Option<u64>,
    fee: Option<u64>,
    context_id: Option<&str>,
    txid: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    let conn = open_audit_db(data_dir)?;
    conn.execute(
        "INSERT INTO audit_log (action, address, amount, fee, context_id, txid, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![action, address, amount, fee, context_id, txid, error],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Read
// ---------------------------------------------------------------------------

pub fn query_log(data_dir: &str, limit: usize, since: Option<&str>) -> Result<Vec<AuditEntry>> {
    let conn = open_audit_db(data_dir)?;

    let (sql, params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = match since {
        Some(ts) => (
            "SELECT id, timestamp, action, address, amount, fee, context_id, txid, error
             FROM audit_log WHERE timestamp >= ?1
             ORDER BY id DESC LIMIT ?2"
                .into(),
            vec![Box::new(ts.to_string()), Box::new(limit as i64)],
        ),
        None => (
            "SELECT id, timestamp, action, address, amount, fee, context_id, txid, error
             FROM audit_log ORDER BY id DESC LIMIT ?1"
                .into(),
            vec![Box::new(limit as i64)],
        ),
    };

    let mut stmt = conn.prepare(&sql)?;
    let params_refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let rows = stmt.query_map(params_refs.as_slice(), |row| {
        Ok(AuditEntry {
            id: row.get(0)?,
            timestamp: row.get(1)?,
            action: row.get(2)?,
            address: row.get(3)?,
            amount: row.get(4)?,
            fee: row.get(5)?,
            context_id: row.get(6)?,
            txid: row.get(7)?,
            error: row.get(8)?,
        })
    })?;

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// Includes unresolved reservations; uncertain broadcasts cannot free budget.
pub fn daily_spent(data_dir: &str) -> Result<u64> {
    let conn = open_audit_db(data_dir)?;
    spent_on(&conn)
}

/// Actions whose successful rows are payments in ZEC. Every row counts toward the daily
/// limit unless a reservation with the same txid already does.
///
/// `pay_cross_chain` is left out on purpose: it records the EVM leg, whose ZEC value is
/// held by a reservation.
const SPEND_ACTIONS: &str = "'confirm_send','approve_send','pay_url','pay_x402','x402_pay',\
    'pay','pay_cross_chain_swap','swap_execute','session_open'";

fn spent_on(conn: &Connection) -> Result<u64> {
    let counted = format!(
        "action IN ({SPEND_ACTIONS}) AND error IS NULL
         AND timestamp >= strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day')
         AND NOT EXISTS(SELECT 1 FROM spend_reservations r WHERE r.txid = a.txid)");
    let unknown: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM audit_log a
          WHERE {counted} AND amount IS NULL AND txid IS NOT NULL)"),
        [], |r| r.get(0))?;
    anyhow::ensure!(!unknown, "POLICY_EXCEEDED: historical spend amount is unknown; reconcile the audit log before spending");
    let total: i64 = conn.query_row(
        &format!("SELECT COALESCE(SUM(total),0) FROM (
          SELECT amount + COALESCE(fee,0) AS total FROM audit_log a
          WHERE {counted} AND amount >= 0
          UNION ALL
          SELECT amount + fee FROM spend_reservations
          WHERE timestamp >= strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day')
        )"), [], |r| r.get(0))?;
    Ok(u64::try_from(total)?)
}

/// Check the minimum interval against the last reservation on disk, so that it also holds
/// between separate runs of the CLI.
pub fn check_spend_interval(data_dir: &str, policy: &crate::policy::SpendingPolicy) -> Result<()> {
    interval_on(&open_audit_db(data_dir)?, policy)
}

fn interval_on(conn: &Connection, policy: &crate::policy::SpendingPolicy) -> Result<()> {
    if policy.min_spend_interval_ms == 0 {
        return Ok(());
    }
    let elapsed: Option<f64> = conn.query_row(
        "SELECT (julianday('now') - julianday(MAX(timestamp))) * 86400000.0 FROM spend_reservations",
        [], |r| r.get(0))?;
    if let Some(elapsed) = elapsed {
        // Negative after the clock was set back: treated as just now.
        let elapsed_ms = elapsed.max(0.0) as u64;
        if elapsed_ms < policy.min_spend_interval_ms {
            anyhow::bail!("{}", crate::policy::PolicyViolation::RateLimited {
                min_interval_ms: policy.min_spend_interval_ms, elapsed_ms });
        }
    }
    Ok(())
}

/// Atomically check policy and reserve amount + fee BEFORE signing.
pub fn reserve_spend(data_dir: &str, address: &str, amount: u64, fee: u64,
    context_id: &Option<String>, policy: &crate::policy::SpendingPolicy) -> Result<i64> {
    reserve(data_dir, address, amount, fee, context_id, policy, None)
}

/// [`reserve_spend`] for something that must be paid at most once, such as an
/// invoice. Refused while any earlier attempt for `reference` is on record.
pub fn reserve_spend_once(data_dir: &str, address: &str, amount: u64, fee: u64,
    context_id: &Option<String>, policy: &crate::policy::SpendingPolicy, reference: &str) -> Result<i64> {
    reserve(data_dir, address, amount, fee, context_id, policy, Some(reference))
}

fn reserve(data_dir: &str, address: &str, amount: u64, fee: u64, context_id: &Option<String>,
    policy: &crate::policy::SpendingPolicy, reference: Option<&str>) -> Result<i64> {
    let total = amount.checked_add(fee).ok_or_else(|| anyhow::anyhow!("Amount overflow"))?;
    let _ = i64::try_from(total)?;
    let mut conn = open_audit_db(data_dir)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(reference) = reference {
        if let Some(earlier) = attempt_on(&tx, reference, Some(address))? {
            anyhow::bail!("{earlier}");
        }
    }
    interval_on(&tx, policy)?;
    let spent = spent_on(&tx)?;
    crate::policy::check_proposal(policy, address, total, context_id, spent)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    tx.execute("INSERT INTO spend_reservations(address, amount, fee, context_id, reference) VALUES (?1,?2,?3,?4,?5)",
        rusqlite::params![address, amount, fee, context_id, reference])?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(id)
}

/// An earlier signing attempt for something that must be paid at most once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierAttempt {
    pub timestamp: String,
    /// `None` if the process stopped before the transaction id was recorded.
    pub txid: Option<String>,
}

impl std::fmt::Display for EarlierAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PAYMENT_ALREADY_ATTEMPTED: this wallet already started a payment for this at {} ({}). \
            Check that payment's status; do not pay it again.", self.timestamp,
            self.txid.as_deref().map_or("transaction id unknown".into(), |t| format!("transaction {t}")))
    }
}

pub fn earlier_attempt(data_dir: &str, reference: &str) -> Result<Option<EarlierAttempt>> {
    attempt_on(&open_audit_db(data_dir)?, reference, None)
}

/// With `address`, a recent spend to it that carries no reference counts too: an
/// older version, or an ordinary send, may have paid the same thing.
fn attempt_on(conn: &Connection, reference: &str, address: Option<&str>) -> Result<Option<EarlierAttempt>> {
    use rusqlite::OptionalExtension;
    Ok(conn.query_row(
        "SELECT timestamp, txid FROM spend_reservations WHERE reference=?1
         OR (reference IS NULL AND address=?2 AND timestamp >= strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day'))
         ORDER BY id DESC LIMIT 1",
        rusqlite::params![reference, address], |r| Ok(EarlierAttempt { timestamp: r.get(0)?, txid: r.get(1)? })).optional()?)
}

/// Return a reservation whose transaction was certainly never broadcast.
/// Never call this after an unclear broadcast.
pub fn release_unsent(data_dir: &str, reservation: i64) -> Result<()> {
    let conn = open_audit_db(data_dir)?;
    conn.execute("DELETE FROM spend_reservations WHERE id=?1 AND txid IS NULL", [reservation])?;
    Ok(())
}

pub fn settle_spend(data_dir: &str, reservation: i64, txid: &str) -> Result<()> {
    let conn = open_audit_db(data_dir)?;
    let changed = conn.execute("UPDATE spend_reservations SET txid=?1 WHERE id=?2 AND txid IS NULL",
        rusqlite::params![txid, reservation])?;
    anyhow::ensure!(changed == 1, "Spend reservation was not found or already settled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("zipher-audit-test-{}-{}",std::process::id(),rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap(); p
    }
    #[test]
    fn accounts_for_all_spends_and_does_not_double_count_reservations() {
        let path=dir(); let d=path.to_str().unwrap();
        log_event(d,"approve_send",Some("a"),Some(20),Some(2),None,Some("old"),None).unwrap();
        log_event(d,"x402_pay",Some("a"),Some(5),Some(1),None,Some("x"),None).unwrap();
        assert_eq!(daily_spent(d).unwrap(),28);
        let policy=crate::policy::SpendingPolicy{daily_limit:100,..Default::default()};
        let id=reserve_spend(d,"a",60,2,&None,&policy).unwrap();
        assert_eq!(daily_spent(d).unwrap(),90);
        assert!(reserve_spend(d,"a",10,1,&None,&policy).is_err());
        settle_spend(d,id,"new").unwrap();
        log_event(d,"confirm_send",Some("a"),Some(60),Some(2),None,Some("new"),None).unwrap();
        assert_eq!(daily_spent(d).unwrap(),90);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn cli_payments_count_and_the_evm_leg_is_not_counted_twice() {
        let path=dir(); let d=path.to_str().unwrap();
        log_event(d,"pay",Some("a"),Some(20),Some(2),None,Some("p"),None).unwrap();
        log_event(d,"pay_cross_chain_swap",Some("a"),Some(30),Some(3),None,Some("s"),None).unwrap();
        log_event(d,"pay_cross_chain",Some("0xa"),Some(30),None,None,Some("evm:1"),None).unwrap();
        log_event(d,"pay",Some("a"),Some(500),None,None,None,Some("refused")).unwrap();
        assert_eq!(daily_spent(d).unwrap(),55);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn the_interval_holds_across_processes() {
        let path=dir(); let d=path.to_str().unwrap();
        let policy=crate::policy::SpendingPolicy{min_spend_interval_ms:60_000,..Default::default()};
        check_spend_interval(d,&policy).unwrap();
        reserve_spend(d,"a",1,1,&None,&policy).unwrap();
        // Nothing here touches the in-memory limiter, which a new process starts without.
        assert!(check_spend_interval(d,&policy).unwrap_err().to_string().contains("RATE_LIMITED"));
        assert!(reserve_spend(d,"a",1,1,&None,&policy).unwrap_err().to_string().contains("RATE_LIMITED"));
        open_audit_db(d).unwrap().execute("UPDATE spend_reservations SET
            timestamp = strftime('%Y-%m-%dT%H:%M:%fZ','now','-61 seconds')",[]).unwrap();
        reserve_spend(d,"a",1,1,&None,&policy).unwrap();
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn unknown_historical_amount_fails_closed() {
        let path=dir(); let d=path.to_str().unwrap();
        log_event(d,"confirm_send",None,None,None,None,Some("old"),None).unwrap();
        assert!(daily_spent(d).is_err());
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn concurrent_reservations_cannot_exceed_daily_budget() {
        let path=dir();
        open_audit_db(path.to_str().unwrap()).unwrap();
        let workers:Vec<_>=(0..4).map(|_| {let p=path.clone();std::thread::spawn(move || {
            reserve_spend(p.to_str().unwrap(),"a",60,1,&None,
                &crate::policy::SpendingPolicy{daily_limit:100,..Default::default()}).is_ok()
        })}).collect();
        assert_eq!(workers.into_iter().filter_map(|t|t.join().ok()).filter(|ok|*ok).count(),1);
        assert_eq!(daily_spent(path.to_str().unwrap()).unwrap(),61);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn an_invoice_is_reserved_once_until_certainly_unsent() {
        let path=dir(); let d=path.to_str().unwrap();
        let policy=crate::policy::SpendingPolicy::default();
        let once=|r| reserve_spend_once(d,"a",10,1,&None,&policy,r);
        let id=once("invoice:1").unwrap();
        // The process died, or the broadcast was unclear: still blocked.
        assert!(once("invoice:1").unwrap_err().to_string().contains("PAYMENT_ALREADY_ATTEMPTED"));
        once("invoice:2").unwrap();
        // Ordinary sends are never blocked, but one to an invoice's address
        // counts as an attempt to pay it.
        reserve_spend(d,"b",10,1,&None,&policy).unwrap();
        reserve_spend(d,"b",10,1,&None,&policy).unwrap();
        assert!(reserve_spend_once(d,"b",10,1,&None,&policy,"invoice:4").is_err());
        settle_spend(d,id,"tx1").unwrap();
        assert!(once("invoice:1").unwrap_err().to_string().contains("transaction tx1"));
        // A settled spend cannot be released.
        release_unsent(d,id).unwrap();
        assert_eq!(earlier_attempt(d,"invoice:1").unwrap().unwrap().txid.as_deref(),Some("tx1"));
        let id=once("invoice:3").unwrap();
        release_unsent(d,id).unwrap();
        once("invoice:3").unwrap();
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn existing_audit_databases_gain_the_reference_column() {
        let path=dir(); let d=path.to_str().unwrap();
        Connection::open(path.join("audit.sqlite")).unwrap().execute_batch(
            "CREATE TABLE spend_reservations(id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
             address TEXT NOT NULL, amount INTEGER NOT NULL, fee INTEGER NOT NULL, context_id TEXT, txid TEXT);
             INSERT INTO spend_reservations(address,amount,fee) VALUES('a',5,1);").unwrap();
        assert_eq!(daily_spent(d).unwrap(),6);
        // The old row paid this address without saying what for.
        assert!(reserve_spend_once(d,"a",10,1,&None,&Default::default(),"invoice:1").is_err());
        reserve_spend_once(d,"b",10,1,&None,&Default::default(),"invoice:1").unwrap();
        assert_eq!(daily_spent(d).unwrap(),17);
        std::fs::remove_dir_all(path).unwrap();
    }
}
