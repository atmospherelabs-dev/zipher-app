//! The one path by which a CLI command spends: read the policy, check it, reserve the amount
//! and fee, sign, then settle the reservation.

use std::future::Future;

use anyhow::Result;

use crate::helpers::*;
use crate::wallet::{checked_send_policy, checked_wallet_policy};
use crate::Config;

pub struct Spend<'a> {
    /// Name in the audit log. It must be in the engine's list of spend actions, or be
    /// covered by its reservation.
    pub action: &'a str,
    /// Where the money goes.
    pub to: &'a str,
    /// Who is paid, which is what the allowlist is about. It differs from `to` when `to` is
    /// the one-time deposit address of a swap that funds a payment.
    pub payee: &'a str,
    pub amount: u64,
    pub memo: Option<String>,
    pub context_id: &'a Option<String>,
}

pub struct Receipt {
    pub txid: String,
    pub amount: u64,
    pub fee: u64,
    /// Set when the payment went out but its accounting needs attention.
    pub warning: Option<String>,
}

/// Refuse early, before any network or wallet access, when the policy cannot be read.
pub fn require_policy(cfg: &Config) -> Result<()> {
    checked_wallet_policy(&cfg.data_dir).map(|_| ())
}

impl Spend<'_> {
    fn log(&self, data_dir: &str, amount: u64, fee: Option<u64>, txid: Option<&str>, error: Option<&str>) -> Result<()> {
        zipher_engine::audit::log_event(
            data_dir,
            self.action,
            Some(self.to),
            Some(amount),
            fee,
            self.context_id.as_deref(),
            txid,
            error,
        )
    }

    /// Check the policy without reserving anything.
    pub fn check(&self, data_dir: &str, amount: u64, fee: u64) -> Result<()> {
        checked_send_policy(data_dir, self.payee, amount, fee, self.context_id)
            .map(|_| ())
            .map_err(|e| self.refused(data_dir, amount, e))
    }

    fn refused(&self, data_dir: &str, amount: u64, error: anyhow::Error) -> anyhow::Error {
        self.log(data_dir, amount, None, None, Some(&error.to_string())).ok();
        error
    }

    /// Reserve `amount + fee`, then run `sign`, which signs and returns the payment's id.
    /// It is never called when the policy refuses. If it fails the reservation stays: the
    /// payment may have gone out anyway.
    pub async fn reserve_and_sign<F, Fut>(
        &self,
        data_dir: &str,
        amount: u64,
        fee: u64,
        sign: F,
    ) -> Result<Receipt>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let reservation = checked_wallet_policy(data_dir)
            .and_then(|policy| {
                zipher_engine::audit::reserve_spend(
                    data_dir, self.payee, amount, fee, self.context_id, &policy,
                )
            })
            .map_err(|e| self.refused(data_dir, amount, e))?;

        let txid = match sign().await {
            Ok(txid) => txid,
            Err(e) => {
                self.log(data_dir, amount, Some(fee), None, Some(&format!("{e:#}"))).ok();
                return Err(e);
            }
        };

        // The money is gone: from here on the caller must get its receipt.
        let warning = zipher_engine::audit::settle_spend(data_dir, reservation, &txid)
            .and_then(|_| self.log(data_dir, amount, Some(fee), Some(&txid), None))
            .err()
            .map(|e| format!("Paid as {txid}, but the audit log could not be updated: {e}. Check it before another payment."));
        if let Some(warning) = &warning {
            eprintln!("Warning: {warning}");
        }
        Ok(Receipt { txid, amount, fee, warning })
    }

    /// Send ZEC. `ready` runs last before signing, with the exact amount to be sent.
    pub async fn send(&self, cfg: &Config, ready: impl FnOnce(u64) -> Result<()>) -> Result<Receipt> {
        self.check(&cfg.data_dir, self.amount, 0)?;
        auto_open(cfg).await?;

        let (amount, fee, _) =
            zipher_engine::send::propose_send(self.to, self.amount, self.memo.clone(), false, false)
                .await?;
        self.check(&cfg.data_dir, amount, fee)?;
        // Anything that can still refuse without signing comes before the reservation.
        zipher_engine::send::preflight_confirm_send().await?;
        let seed = read_seed(&cfg.data_dir)?;
        ready(amount)?;

        if cfg.human {
            eprintln!(
                "Paying {:.8} ZEC + {:.8} fee to {}",
                amount as f64 / 1e8,
                fee as f64 / 1e8,
                self.to
            );
        }
        let receipt = self
            .reserve_and_sign(&cfg.data_dir, amount, fee, || {
                zipher_engine::send::confirm_send(&seed)
            })
            .await?;
        delete_pending(&cfg.data_dir);
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new(policy: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "zipher-cli-spend-{}-{:?}-{}",
                std::process::id(),
                std::thread::current().id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("policy.toml"), policy).unwrap();
            Self(path)
        }
        pub fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn spend<'a>(action: &'a str) -> Spend<'a> {
        Spend { action, to: "shop", payee: "shop", amount: 0, memo: None, context_id: &None }
    }

    #[tokio::test]
    async fn every_command_counts_toward_the_daily_limit_once() {
        for action in ["pay", "x402_pay", "swap_execute", "session_open", "pay_cross_chain_swap", "pay_cross_chain"] {
            let dir = Dir::new("daily_limit = 100\n");
            let receipt = spend(action)
                .reserve_and_sign(dir.path(), 60, 10, || async { Ok("tx1".to_string()) })
                .await
                .unwrap();
            assert!(receipt.warning.is_none());
            assert_eq!(zipher_engine::audit::daily_spent(dir.path()).unwrap(), 70, "{action}");

            let signed = Cell::new(false);
            let second = spend(action)
                .reserve_and_sign(dir.path(), 25, 10, || async {
                    signed.set(true);
                    Ok("tx2".to_string())
                })
                .await;
            assert!(second.is_err() && !signed.get(), "{action}");
        }
    }

    #[tokio::test]
    async fn a_failed_broadcast_keeps_its_budget() {
        let dir = Dir::new("daily_limit = 100\n");
        let result = spend("pay")
            .reserve_and_sign(dir.path(), 60, 10, || async { Err(anyhow::anyhow!("timeout")) })
            .await;
        assert!(result.is_err());
        assert_eq!(zipher_engine::audit::daily_spent(dir.path()).unwrap(), 70);
    }

    #[tokio::test]
    async fn an_unreadable_policy_or_record_stops_the_payment() {
        for broken in ["policy.toml", "audit.sqlite"] {
            let dir = Dir::new("");
            std::fs::write(dir.0.join(broken), "max_per_tx = [broken").unwrap();
            assert!(spend("pay").check(dir.path(), 1, 1).is_err(), "{broken}");
            let signed = Cell::new(false);
            let result = spend("pay")
                .reserve_and_sign(dir.path(), 1, 1, || async {
                    signed.set(true);
                    Ok("tx".to_string())
                })
                .await;
            assert!(result.is_err() && !signed.get(), "{broken}");
        }
    }

    #[tokio::test]
    async fn a_payment_already_made_keeps_its_receipt_when_the_record_fails() {
        let dir = Dir::new("");
        let receipt = spend("pay")
            .reserve_and_sign(dir.path(), 1, 1, || async {
                std::fs::write(dir.0.join("audit.sqlite"), "broken").unwrap();
                std::fs::remove_file(dir.0.join("audit.sqlite-wal")).ok();
                Ok("tx".to_string())
            })
            .await
            .unwrap();
        assert_eq!(receipt.txid, "tx");
        assert!(receipt.warning.unwrap().contains("tx"));
    }
}
