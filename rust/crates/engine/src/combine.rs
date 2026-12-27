//! Combine many small Ironwood notes into fewer, larger ones.
//!
//! A payment can spend about 78 notes before nodes refuse to relay it (see
//! [`crate::tx_size`]). Each merge spends up to [`MAX_MERGE_INPUTS`] of the
//! smallest notes and returns their value, less the fee, to the wallet's own change address.
//!
//! * Ironwood only. Merging across pools would publish the amount moved; older
//!   Orchard notes go through the pool migration instead.
//! * The largest note is left alone, so the wallet can still pay from it while
//!   the merges confirm.
//! * A note worth no more than the fee for spending it is left alone.

use anyhow::Result;
use nonempty::NonEmpty;
use zcash_client_backend::data_api::wallet::input_selection::{LockFilter, LockedInputPolicy};
use zcash_client_backend::data_api::wallet::ConfirmationsPolicy;
use zcash_client_backend::data_api::{InputSource, MaxSpendMode, TargetValue, WalletRead};
use zcash_client_backend::fees::{ChangeValue, TransactionBalance};
use zcash_client_backend::proposal::{Proposal, ShieldedInputs};
use zcash_client_backend::wallet::{Note, ReceivedNote};
use zcash_client_sqlite::ReceivedNoteId;
use zcash_primitives::transaction::fees::{zip317, FeeRule};
use zcash_protocol::consensus::{BlockHeight, Network, NetworkUpgrade, Parameters};
use zcash_protocol::value::Zatoshis;
use zcash_protocol::ShieldedPool;

use crate::fees::{self, FeeSnapshot};
use crate::send::{prepare_proposal, store_pending_send, DbType, ProposalType};

/// Merging fewer notes than this costs a fee for little benefit.
const MIN_MERGE_INPUTS: usize = 10;

/// Well below what nodes relay, because proving runs on phones: it peaks near
/// 230 MB plus 18 MB per note (measured: 750 MB for 30, 1.45 GB for 78).
/// Smaller merges cost no more, since the fee is per note.
const MAX_MERGE_INPUTS: usize = 30;

/// What combining would do now. Fees are for all merges together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CombinePlan {
    /// Spendable Ironwood notes.
    pub notes: u32,
    /// Transactions needed. Zero when there is nothing worth merging.
    pub merges: u32,
    /// Notes those transactions spend.
    pub merged_notes: u32,
    pub total_fee: u64,
}

impl CombinePlan {
    /// Notes left once every merge confirms.
    pub fn notes_after(&self) -> u32 {
        self.notes - self.merged_notes + self.merges
    }
}

/// One reviewed merge, waiting for `send::confirm_send_detailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CombineProposal {
    pub notes: u32,
    /// Value returned to the wallet.
    pub amount: u64,
    pub fee: u64,
}

/// Split note values into merges, returning indexes into `values`.
fn plan_merges(values: &[u64], fee_per_note: u64, max_inputs: usize) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..values.len())
        .filter(|i| values[*i] > fee_per_note)
        .collect();
    order.sort_by_key(|i| values[*i]);
    order.pop();
    order
        .chunks(max_inputs)
        .filter(|merge| merge.len() >= MIN_MERGE_INPUTS)
        .map(<[usize]>::to_vec)
        .collect()
}

/// Notes one merge may spend within `max_fee`.
fn affordable_inputs(max_fee: u64, fee_per_note: u64) -> usize {
    let notes = usize::try_from(max_fee / fee_per_note.max(1)).unwrap_or(usize::MAX);
    // `plan_merges` drops merges below the minimum, and cannot chunk by zero.
    notes.clamp(1, MAX_MERGE_INPUTS)
}

fn merge_fee(
    rule: &zip317::FeeRule,
    params: &Network,
    target: BlockHeight,
    notes: usize,
) -> Result<Zatoshis> {
    rule.fee_required(params, target, [], [], 0, 0, 0, notes)
        .map_err(|e| anyhow::anyhow!("Combine fee: {e:?}"))
}

type IronwoodNote = ReceivedNote<ReceivedNoteId, orchard::note::Note>;

struct Spendable {
    notes: Vec<IronwoodNote>,
    target: zcash_client_backend::data_api::wallet::TargetHeight,
    anchor: BlockHeight,
}

fn spendable_notes(db: &DbType, params: &Network) -> Result<Option<Spendable>> {
    let policy = ConfirmationsPolicy::MIN;
    let Some((target, anchor)) = db
        .get_target_and_anchor_heights(policy.trusted())
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
    else {
        return Ok(None);
    };
    if !params.is_nu_active(NetworkUpgrade::Nu6_3, target.into()) {
        return Ok(None);
    }
    let account = db
        .get_account_ids()
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No accounts"))?;
    let notes = db
        .select_spendable_notes(
            account,
            TargetValue::AllFunds(MaxSpendMode::MaxSpendable),
            &[ShieldedPool::Ironwood],
            target,
            policy,
            &[],
            LockFilter::Policy(&LockedInputPolicy::default()),
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .ironwood()
        .to_vec();
    Ok(Some(Spendable {
        notes,
        target,
        anchor,
    }))
}

fn values(notes: &[IronwoodNote]) -> Vec<u64> {
    notes.iter().map(|n| n.note().value().inner()).collect()
}

fn build_merge(
    notes: Vec<IronwoodNote>,
    spendable: &Spendable,
    rule: zip317::FeeRule,
    params: &Network,
) -> Result<ProposalType> {
    let fee = merge_fee(&rule, params, spendable.target.into(), notes.len())?;
    let total = values(&notes)
        .into_iter()
        .try_fold(0u64, u64::checked_add)
        .and_then(|total| total.checked_sub(u64::from(fee)))
        .filter(|amount| *amount > 0)
        .ok_or_else(|| anyhow::anyhow!("These notes are worth less than the fee"))?;
    let amount = Zatoshis::from_u64(total).map_err(|_| anyhow::anyhow!("Invalid amount"))?;
    let balance = TransactionBalance::new(vec![ChangeValue::ironwood(amount, None)], fee)
        .map_err(|e| anyhow::anyhow!("Combine balance: {e:?}"))?;
    let inputs = NonEmpty::from_vec(
        notes
            .into_iter()
            .map(|n| {
                n.map_note(|note| Note::Orchard {
                    note,
                    pool: orchard::ValuePool::Ironwood,
                })
            })
            .collect(),
    )
    .map(ShieldedInputs::from_parts);
    // No payment: the merged value is change, so it goes to the wallet's own
    // internal address and history does not show it as a payment.
    Proposal::single_step(
        zip321::TransactionRequest::empty(),
        Default::default(),
        vec![],
        inputs,
        spendable.anchor,
        balance,
        rule,
        spendable.target,
        ConfirmationsPolicy::MIN,
        false,
        true,
    )
    .map_err(|e| anyhow::anyhow!("Combine proposal: {e:?}"))
}

/// Spendable Ironwood notes, read from the wallet without using the network.
pub async fn spendable_note_count() -> Result<u32> {
    let (db, params) = crate::send::open_active_wallet().await?;
    Ok(spendable_notes(&db, &params)?.map_or(0, |s| s.notes.len() as u32))
}

fn plan(db: &DbType, params: &Network, snapshot: &FeeSnapshot) -> Result<CombinePlan> {
    let Some(spendable) = spendable_notes(db, params)? else {
        return Ok(CombinePlan::default());
    };
    let rule = snapshot.fee_rule()?;
    let merges = plan_merges(
        &values(&spendable.notes),
        snapshot.marginal_fee(),
        MAX_MERGE_INPUTS,
    );
    let mut total_fee = 0u64;
    for merge in &merges {
        total_fee += u64::from(merge_fee(
            &rule,
            params,
            spendable.target.into(),
            merge.len(),
        )?);
    }
    Ok(CombinePlan {
        notes: spendable.notes.len() as u32,
        merges: merges.len() as u32,
        merged_notes: merges.iter().map(Vec::len).sum::<usize>() as u32,
        total_fee,
    })
}

/// How many merges combining needs now, and what they cost.
pub async fn combine_plan() -> Result<CombinePlan> {
    crate::sync::ensure_synced().await?;
    let snapshot = fees::snapshot(false).await?;
    let (db, params) = crate::send::open_active_wallet().await?;
    plan(&db, &params, &snapshot)
}

/// Review the next merge and leave it pending. Confirm it with
/// `send::confirm_send_detailed`, then call again: notes already merged are
/// spent, and a merged note is not picked again before it confirms.
///
/// `max_fee` is what remains of the total the user approved. A merge that
/// confirms during the run adds a note, so without it a later merge could grow
/// past the plan. Returns `None` when nothing is left to merge for that fee.
pub async fn propose_combine(max_fee: u64) -> Result<Option<CombineProposal>> {
    crate::sync::ensure_synced().await?;
    let snapshot = fees::snapshot(false).await?;
    let (db, params) = prepare_proposal(&snapshot).await?;
    let Some(spendable) = spendable_notes(&db, &params)? else {
        return Ok(None);
    };
    let Some(merge) = plan_merges(
        &values(&spendable.notes),
        snapshot.marginal_fee(),
        affordable_inputs(max_fee, snapshot.marginal_fee()),
    )
    .into_iter()
    .next() else {
        return Ok(None);
    };
    let notes: Vec<_> = merge.iter().map(|i| spendable.notes[*i].clone()).collect();
    let count = notes.len() as u32;
    let proposal = build_merge(notes, &spendable, snapshot.fee_rule()?, &params)?;
    let balance = proposal.steps().first().balance();
    let fee = u64::from(balance.fee_required());
    let amount = u64::from(balance.total()) - fee;
    store_pending_send(proposal, snapshot).await?;
    Ok(Some(CombineProposal {
        notes: count,
        amount,
        fee,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEE: u64 = 5_000;

    #[test]
    fn small_notes_merge_first_and_the_largest_stays_spendable() {
        // 100 notes, largest first, so the order cannot come from the input.
        let values: Vec<u64> = (0..100).map(|i| 1_000_000 - i * 1_000).collect();
        let merges = plan_merges(&values, FEE, 78);
        assert_eq!(merges.iter().map(Vec::len).collect::<Vec<_>>(), [78, 21]);
        assert_eq!(merges[0][0], 99, "smallest first");
        assert!(merges.iter().flatten().all(|i| *i != 0), "largest is kept");
        let mut seen: Vec<_> = merges.into_iter().flatten().collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 99, "no note is merged twice");
    }

    #[test]
    fn notes_not_worth_their_fee_are_left_alone() {
        let mut values = vec![FEE; 50];
        assert!(plan_merges(&values, FEE, 78).is_empty());
        values.extend([FEE + 1; 11]);
        let merges = plan_merges(&values, FEE, 78);
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0].len(), 10);
        assert!(merges[0].iter().all(|i| values[*i] > FEE));
    }

    #[test]
    fn a_handful_of_notes_is_not_worth_a_merge() {
        assert!(plan_merges(&[], FEE, 78).is_empty());
        assert!(plan_merges(&[1_000_000], FEE, 78).is_empty());
        assert!(plan_merges(&[1_000_000; MIN_MERGE_INPUTS], FEE, 78).is_empty());
        // 80 notes: one full merge; the single note left over is skipped.
        assert_eq!(plan_merges(&[1_000_000; 80], FEE, 78).len(), 1);
    }

    #[test]
    fn a_merge_never_costs_more_than_what_was_approved() {
        assert_eq!(affordable_inputs(u64::MAX, FEE), MAX_MERGE_INPUTS);
        // 71 notes plan as 30, 30 and 10. If the first two confirm early, 13
        // notes are spendable; the last merge still spends the 10 approved.
        let mut values = vec![100_000; 11];
        values.extend([3_000_000; 2]);
        let merges = plan_merges(&values, FEE, affordable_inputs(10 * FEE, FEE));
        assert_eq!(merges[0].len(), 10);
        assert!(merges[0].iter().all(|i| values[*i] == 100_000));
        // A higher network fee affords fewer notes, or no merge at all.
        assert!(plan_merges(&values, 2 * FEE, affordable_inputs(10 * FEE, 2 * FEE)).is_empty());
        assert!(plan_merges(&values, FEE, affordable_inputs(0, FEE)).is_empty());
    }

    #[test]
    fn the_plan_reports_what_remains() {
        let plan = CombinePlan {
            notes: 100,
            merges: 2,
            merged_notes: 99,
            total_fee: 0,
        };
        assert_eq!(plan.notes_after(), 3);
    }
}
