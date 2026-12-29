//! `zipher pair` / `zipher unpair`: link this agent to a Zipher phone for
//! approvals. Pairing is operator-only: the link contains a one-time secret,
//! so it is shown only in an interactive terminal and never written to disk.

use std::io::{self, IsTerminal as _};
use std::time::Duration;

use anyhow::{bail, Result};
use zipher_engine::hitl::{self, PairingProgress};

use crate::Config;

pub async fn cmd_pair(cfg: &Config, agent_name: &str, relay_url: Option<&str>, no_tor: bool) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("`zipher pair` must run in an interactive terminal: the pairing link contains a one-time secret that agents must not see.");
    }
    if !no_tor {
        println!("  Connecting to Tor (first time can take a minute)…");
    }
    let session = hitl::start_pairing(&cfg.data_dir, relay_url, agent_name, !no_tor).await?;
    let start = &session.start;

    println!();
    println!("  Scan this with Zipher on your phone (Settings > Agent approvals):");
    println!();
    match qrcode::QrCode::new(start.uri.as_bytes()) {
        Ok(code) => {
            let art = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .dark_color(qrcode::render::unicode::Dense1x2::Light)
                .light_color(qrcode::render::unicode::Dense1x2::Dark)
                .quiet_zone(true)
                .build();
            for line in art.lines() {
                println!("  {line}");
            }
        }
        Err(_) => println!("  {}", start.uri),
    }
    println!();
    println!("  Check code: {}   (the phone must show the same code)", start.check_code);
    println!("  Relay:      {} ({})", start.relay_url, if start.tor { "over Tor" } else { "direct" });
    println!("  Waiting up to {} minutes…", start.expires_in_secs / 60);

    loop {
        match session.poll(&cfg.data_dir).await? {
            PairingProgress::Waiting => tokio::time::sleep(Duration::from_secs(2)).await,
            PairingProgress::Confirm { code } => {
                println!();
                println!("  A phone answered. Its screen should now show: {code}");
                print!("  Does your phone show {code}? [y/N] ");
                io::Write::flush(&mut io::stdout())?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                if !matches!(line.trim(), "y" | "Y" | "yes") {
                    session.reject(&cfg.data_dir).await?;
                    bail!("Not paired: the codes did not match. Someone else may have scanned the pairing code; run `zipher pair` again somewhere private.");
                }
                session.confirm(&cfg.data_dir).await?;
                println!();
                println!("  Paired.");
                match crate::wallet::checked_wallet_policy(&cfg.data_dir) {
                    Ok(p) => println!("  {}", what_reaches_the_phone(&p)),
                    Err(e) => println!("  Payments stay blocked until policy.toml is fixed: {e:#}"),
                }
                return Ok(());
            }
            PairingProgress::Expired => bail!("The pairing code expired. Run `zipher pair` again."),
        }
    }
}

/// The per-payment limit is checked before the approval threshold, so a policy
/// can leave nothing for the phone to approve. Say so instead of promising it.
fn what_reaches_the_phone(p: &zipher_engine::policy::SpendingPolicy) -> String {
    let zec = |zat: u64| format!("{} ZEC", zat as f64 / 1e8);
    if p.approval_threshold == 0 {
        return "No payment asks your phone yet: the approval threshold is off. Set it with: zipher policy set --field approval_threshold --value <zatoshis>".into();
    }
    if p.max_per_tx != 0 && p.max_per_tx <= p.approval_threshold {
        return format!(
            "No payment asks your phone yet: payments above {} are refused before they reach the approval threshold of {}. Raise the limit with: zipher policy set --field max_per_tx --value <zatoshis>",
            zec(p.max_per_tx), zec(p.approval_threshold));
    }
    format!("Sends above {} now ask your phone first. Smaller ones don't.", zec(p.approval_threshold))
}

pub async fn cmd_unpair(cfg: &Config) -> Result<()> {
    hitl::unpair(&cfg.data_dir).await?;
    println!("Unpaired. Sends above the approval threshold are refused until you pair again.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zipher_engine::policy::SpendingPolicy;

    #[test]
    fn pairing_says_what_the_phone_will_be_asked() {
        assert!(what_reaches_the_phone(&SpendingPolicy::cautious()).starts_with("No payment asks"));
        assert!(what_reaches_the_phone(&SpendingPolicy::default()).starts_with("No payment asks"));
        let raised = SpendingPolicy { max_per_tx: 10_000_000, ..SpendingPolicy::cautious() };
        assert!(what_reaches_the_phone(&raised).starts_with("Sends above 0.05 ZEC"));
    }
}
