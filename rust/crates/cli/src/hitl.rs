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
    println!("  Scan this with Zipher on your phone (More > Agent > Scan Pairing Code):");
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
        match session.poll().await? {
            PairingProgress::Waiting => tokio::time::sleep(Duration::from_secs(2)).await,
            PairingProgress::Confirm => {
                println!();
                println!("  A phone answered. If your phone shows an error or no code, press Enter to stop:");
                println!("  someone else may have scanned the pairing code.");
                let mut tries = 0;
                let typed = loop {
                    print!("  Type the 6-digit code your phone shows under \"Confirm on your computer\": ");
                    io::Write::flush(&mut io::stdout())?;
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    tries += 1;
                    if session.code_matches(&line).await {
                        break line;
                    }
                    if line.trim().is_empty() || tries == 3 {
                        session.reject().await?;
                        bail!("Not paired: the phone that answered has another code. Someone else may have scanned the pairing code; run `zipher pair` again somewhere private.");
                    }
                    println!("  That is not the code of the phone that answered.");
                };
                session.confirm(&cfg.data_dir, &typed).await?;
                println!();
                println!("  Paired.");
                println!("  If you updated Zipher, restart your agent now: a wallet server that was already running does not know about this phone and pays without asking it.");
                if hitl::await_wake_target(&cfg.data_dir, Duration::from_secs(20)).await.unwrap_or(false) {
                    println!("  Your phone will get a notification when an approval is waiting.");
                } else {
                    println!("  Notifications are not set up: open Zipher when your agent says it is waiting.");
                }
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

/// The limits are checked before the phone is asked, so say what reaches it.
fn what_reaches_the_phone(p: &zipher_engine::policy::SpendingPolicy) -> String {
    let zec = |zat: u64| format!("{} ZEC", zat as f64 / 1e8);
    let raise = "Change it with: zipher policy set --field max_per_tx --value <zatoshis>";
    if p.approve_every_payment {
        return match p.max_per_tx {
            0 => "Your agent now asks your phone before every payment.".into(),
            max => format!("Your agent now asks your phone before every payment. Payments above {} are refused without asking. {raise}", zec(max)),
        };
    }
    if p.approval_threshold == 0 {
        return "No payment asks your phone: that is turned off. Turn it on with: zipher policy set --field approve_every_payment --value true".into();
    }
    if p.max_per_tx != 0 && p.max_per_tx <= p.approval_threshold {
        return format!(
            "No payment asks your phone: payments above {} are refused before they reach the approval threshold of {}. {raise}",
            zec(p.max_per_tx), zec(p.approval_threshold));
    }
    format!("Your agent asks your phone before payments above {}, and pays smaller ones without asking.", zec(p.approval_threshold))
}

pub async fn cmd_unpair(cfg: &Config) -> Result<()> {
    hitl::unpair(&cfg.data_dir).await?;
    println!("Unpaired. Nobody is asked any more: your agent can pay on its own up to the approval threshold, within your limits (`zipher policy show`). Larger payments are refused.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zipher_engine::policy::SpendingPolicy;

    #[test]
    fn pairing_says_what_the_phone_will_be_asked() {
        let says = |p: SpendingPolicy| what_reaches_the_phone(&p);
        assert!(says(SpendingPolicy::cautious()).contains("every payment. Payments above 0.01 ZEC are refused"));
        assert!(says(SpendingPolicy::default()).ends_with("every payment."));
        let threshold = SpendingPolicy { approve_every_payment: false, ..SpendingPolicy::cautious() };
        assert!(says(threshold.clone()).starts_with("No payment asks"));
        assert!(says(SpendingPolicy { approval_threshold: 0, ..threshold.clone() }).starts_with("No payment asks"));
        assert!(says(SpendingPolicy { max_per_tx: 10_000_000, ..threshold }).contains("payments above 0.05 ZEC"));
    }
}
