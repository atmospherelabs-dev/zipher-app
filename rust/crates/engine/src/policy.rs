use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Policy config (persisted as TOML)
// ---------------------------------------------------------------------------

/// A field missing from the file takes its value from
/// [`SpendingPolicy::cautious`]: leaving a line out must not lift a limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default = "SpendingPolicy::cautious")]
pub struct SpendingPolicy {
    /// Maximum zatoshis per single transaction (0 = unlimited)
    pub max_per_tx: u64,

    /// Rolling 24-hour spending cap in zatoshis (0 = unlimited)
    pub daily_limit: u64,

    /// Minimum milliseconds between consecutive confirm_send calls
    pub min_spend_interval_ms: u64,

    /// If true, every propose_send must include a context_id
    pub require_context_id: bool,

    /// Amount in zatoshis above which APPROVAL_REQUIRED is returned
    /// (0 = no approval threshold)
    pub approval_threshold: u64,

    /// With a paired phone, an agent's payments all need its approval,
    /// whatever their amount.
    pub approve_every_payment: bool,

    /// If non-empty, only these destination addresses are permitted
    pub allowlist: Vec<String>,

    /// Set for one check when `approve_every_payment` applies. Never saved.
    #[serde(skip)]
    pub ask_always: bool,
}

impl Default for SpendingPolicy {
    fn default() -> Self {
        Self {
            max_per_tx: 0,
            daily_limit: 0,
            min_spend_interval_ms: 0,
            require_context_id: false,
            approval_threshold: 0,
            approve_every_payment: true,
            allowlist: Vec::new(),
            ask_always: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Policy error codes (deterministic, agent-consumable)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub enum PolicyViolation {
    PerTxExceeded {
        max: u64,
        requested: u64,
    },
    DailyLimitExceeded {
        limit: u64,
        spent_today: u64,
        requested: u64,
    },
    AddressNotAllowed {
        address: String,
    },
    ContextRequired,
    ApprovalRequired {
        amount: u64,
        threshold: u64,
    },
    RateLimited {
        min_interval_ms: u64,
        elapsed_ms: u64,
    },
}

impl std::fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PerTxExceeded { max, requested } => write!(
                f,
                "POLICY_EXCEEDED: amount {} exceeds per-tx cap {}",
                requested, max
            ),
            Self::DailyLimitExceeded {
                limit,
                spent_today,
                requested,
            } => write!(
                f,
                "POLICY_EXCEEDED: {} + today's {} exceeds daily limit {}",
                requested, spent_today, limit
            ),
            Self::AddressNotAllowed { address } => write!(
                f,
                "ADDRESS_NOT_ALLOWED: {} is not in the allowlist",
                address
            ),
            Self::ContextRequired => write!(
                f,
                "CONTEXT_REQUIRED: policy requires a context_id for every spend"
            ),
            Self::ApprovalRequired { threshold: 0, .. } => write!(
                f,
                "APPROVAL_REQUIRED: every payment needs the owner's approval on their paired phone"
            ),
            Self::ApprovalRequired { amount, threshold } => write!(
                f,
                "APPROVAL_REQUIRED: amount {} exceeds approval threshold {}",
                amount, threshold
            ),
            Self::RateLimited {
                min_interval_ms,
                elapsed_ms,
            } => write!(
                f,
                "RATE_LIMITED: {}ms since last send, minimum is {}ms",
                elapsed_ms, min_interval_ms
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Rate limiter state (in-memory)
// ---------------------------------------------------------------------------

static LAST_CONFIRM: Mutex<Option<Instant>> = Mutex::new(None);

pub fn record_confirm() {
    *LAST_CONFIRM.lock().unwrap() = Some(Instant::now());
}

// ---------------------------------------------------------------------------
// Policy file I/O
// ---------------------------------------------------------------------------

fn policy_path(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("policy.toml")
}

impl SpendingPolicy {
    /// What applies until the operator writes a policy. A missing file must
    /// never mean "no limits": an agent would then be able to spend everything.
    pub fn cautious() -> Self {
        Self {
            max_per_tx: 1_000_000,
            daily_limit: 10_000_000,
            approval_threshold: 5_000_000,
            ..Self::default()
        }
    }
}

/// Signing must distinguish an absent policy from an unreadable/corrupt one.
/// Absent means [`SpendingPolicy::cautious`]; unreadable is an error.
pub fn load_policy_checked(data_dir: &str) -> Result<SpendingPolicy> {
    let path = policy_path(data_dir);
    if !crate::private_file::exists(&path)? {
        return Ok(SpendingPolicy::cautious());
    }
    Ok(toml::from_str(&std::fs::read_to_string(&path)?)?)
}

/// The rules for an agent acting on its own. With a paired phone it must ask
/// for every payment, unless the operator turned that off. A pairing that
/// cannot be read is an error: it must not read as "nobody to ask".
pub fn load_agent_policy(data_dir: &str) -> Result<SpendingPolicy> {
    let mut policy = load_policy_checked(data_dir)?;
    policy.ask_always = (crate::hitl::is_paired(data_dir)? && policy.approve_every_payment) || crate::hitl::phone_left(data_dir)?;
    Ok(policy)
}

/// Write the first policy. Returns false, changing nothing, if one exists.
pub fn create_policy(data_dir: &str, policy: &SpendingPolicy) -> Result<bool> {
    Ok(crate::private_file::create(&policy_path(data_dir), toml::to_string_pretty(policy)?.as_bytes())?)
}

pub fn save_policy(data_dir: &str, policy: &SpendingPolicy) -> Result<()> {
    let path = policy_path(data_dir);
    crate::private_file::exists(&path)?;
    crate::private_file::replace(&path, toml::to_string_pretty(policy)?.as_bytes())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Policy enforcement
// ---------------------------------------------------------------------------

/// EVM addresses are the same in any letter case; every other address must match exactly.
pub fn same_address(a: &str, b: &str) -> bool {
    a == b || (a.starts_with("0x") && a.eq_ignore_ascii_case(b))
}

/// Check a proposed send against policy. Returns Ok(()) or the violation.
pub fn check_proposal(
    policy: &SpendingPolicy,
    address: &str,
    amount: u64,
    context_id: &Option<String>,
    daily_spent: u64,
) -> std::result::Result<(), PolicyViolation> {
    if policy.require_context_id {
        match context_id {
            None => return Err(PolicyViolation::ContextRequired),
            Some(id) if id.trim().is_empty() => return Err(PolicyViolation::ContextRequired),
            _ => {}
        }
    }

    if policy.max_per_tx > 0 && amount > policy.max_per_tx {
        return Err(PolicyViolation::PerTxExceeded {
            max: policy.max_per_tx,
            requested: amount,
        });
    }

    if policy.daily_limit > 0 && daily_spent.checked_add(amount).map_or(true, |total| total > policy.daily_limit) {
        return Err(PolicyViolation::DailyLimitExceeded {
            limit: policy.daily_limit,
            spent_today: daily_spent,
            requested: amount,
        });
    }

    if !policy.allowlist.is_empty() && !policy.allowlist.iter().any(|a| same_address(a, address)) {
        return Err(PolicyViolation::AddressNotAllowed {
            address: address.to_string(),
        });
    }

    if policy.ask_always {
        return Err(PolicyViolation::ApprovalRequired { amount, threshold: 0 });
    }

    if policy.approval_threshold > 0 && amount > policy.approval_threshold {
        return Err(PolicyViolation::ApprovalRequired {
            amount,
            threshold: policy.approval_threshold,
        });
    }

    Ok(())
}

/// Check rate limiting before a confirm_send.
pub fn check_rate_limit(policy: &SpendingPolicy) -> std::result::Result<(), PolicyViolation> {
    if policy.min_spend_interval_ms == 0 {
        return Ok(());
    }

    let guard = LAST_CONFIRM.lock().unwrap();
    if let Some(last) = *guard {
        let elapsed = last.elapsed().as_millis() as u64;
        if elapsed < policy.min_spend_interval_ms {
            return Err(PolicyViolation::RateLimited {
                min_interval_ms: policy.min_spend_interval_ms,
                elapsed_ms: elapsed,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod missing_policy_tests {
    use super::*;

    #[test]
    fn a_missing_policy_file_still_limits_payments() {
        let dir = std::env::temp_dir().join(format!("zipher-no-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let policy = load_policy_checked(dir.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(check_proposal(&policy, "u1x", 1_000_000, &None, 0).is_ok());
        assert!(check_proposal(&policy, "u1x", 1_000_001, &None, 0).is_err());
        assert!(check_proposal(&policy, "u1x", 1_000_000, &None, 9_500_000).is_err());
    }

    #[test]
    fn a_line_left_out_of_the_policy_keeps_its_limit() {
        let dir = std::env::temp_dir().join(format!("zipher-part-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        std::fs::write(dir.join("policy.toml"), "max_per_tx = 0\n").unwrap();
        let policy = load_policy_checked(d).unwrap();
        assert_eq!(policy.max_per_tx, 0, "turned off on purpose");
        assert_eq!(policy.daily_limit, SpendingPolicy::cautious().daily_limit);
        assert!(policy.approve_every_payment);

        assert!(!create_policy(d, &SpendingPolicy::cautious()).unwrap(), "an existing policy stays");
        assert_eq!(load_policy_checked(d).unwrap().max_per_tx, 0);

        let changed = SpendingPolicy { approve_every_payment: false, ask_always: true, ..policy };
        save_policy(d, &changed).unwrap();
        let back = load_policy_checked(d).unwrap();
        assert!(!back.approve_every_payment && !back.ask_always);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("policy.toml")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            // A link could swap the rules for a file someone else writes.
            std::fs::rename(dir.join("policy.toml"), dir.join("elsewhere.toml")).unwrap();
            std::os::unix::fs::symlink(dir.join("elsewhere.toml"), dir.join("policy.toml")).unwrap();
            assert!(load_policy_checked(d).is_err());
            assert!(save_policy(d, &changed).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_paired_phone_is_asked_for_every_payment() {
        let policy = SpendingPolicy { ask_always: true, ..SpendingPolicy::cautious() };
        let ask = check_proposal(&policy, "u1x", 1, &None, 0).unwrap_err();
        assert!(matches!(ask, PolicyViolation::ApprovalRequired { .. }) && ask.to_string().contains("APPROVAL_REQUIRED"));
        // The limits still come first: the phone is not asked past them.
        assert!(matches!(check_proposal(&policy, "u1x", 1_000_001, &None, 0), Err(PolicyViolation::PerTxExceeded { .. })));
    }
}
