//! Refuse a transaction nodes will not relay, before anything is signed.
//!
//! The wallet SDK only checks the 2 MB block limit. Nodes refuse far smaller
//! transactions, and by then the wallet has stored the transaction and its
//! notes stay unspendable until it expires. Every note spent adds an action of
//! about 3.2 KB, so a wallet holding many small notes reaches the relay limit.

use std::fmt;

use anyhow::Result;
use zcash_client_backend::proposal::{Proposal, Step};
use zcash_primitives::transaction::builder::BundlePadding;
use zcash_primitives::transaction::components::orchard::bundle_version_for_branch;
use zcash_protocol::consensus::{BlockHeight, Network};
use zcash_protocol::PoolType;

/// Zakura relays up to 320,000 bytes since v1.10; other nodes keep the older
/// 250,000. A payment should pass through either.
pub(crate) const MAX_RELAY_BYTES: usize = 250_000;

const HEADER: usize = 4 * 5;
/// Outpoint, script length, P2PKH signature script, sequence.
const TRANSPARENT_INPUT: usize = 32 + 4 + 1 + (1 + 73 + 1 + 33) + 4;
const TRANSPARENT_OUTPUT: usize = 8 + 1 + 25;
const SAPLING_SPEND: usize = 96 + 192 + 64;
const SAPLING_OUTPUT: usize = 756 + 192;
const SAPLING_FIXED: usize = 8 + 32 + 64;
/// Action description and its spend authorization signature.
const ACTION: usize = 820 + 64;
/// Flags, value balance, anchor and binding signature.
const ACTIONS_FIXED: usize = 1 + 8 + 32 + 64;
/// Upper bound for one CompactSize count.
const COUNT: usize = 5;

/// What the built transaction will contain, after padding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Shape {
    pub transparent_inputs: usize,
    pub transparent_outputs: usize,
    pub sapling_spends: usize,
    pub sapling_outputs: usize,
    pub orchard_actions: usize,
    pub ironwood_actions: usize,
}

impl Shape {
    fn of_step<N>(step: &Step<N>, params: &Network, target: BlockHeight) -> Result<Self> {
        let branch = crate::network_upgrade::branch_at(params, u32::from(target));
        let actions = |pool: orchard::ValuePool, kind: PoolType| -> Result<usize> {
            if !step.involves(kind) {
                return Ok(0);
            }
            let version = bundle_version_for_branch(branch, pool)
                .ok_or_else(|| anyhow::anyhow!("{kind:?} is not available at this height"))?;
            match pool {
                orchard::ValuePool::Orchard => {
                    step.orchard_action_count(BundlePadding::DEFAULT, version)
                }
                orchard::ValuePool::Ironwood => {
                    step.ironwood_action_count(step.ironwood_bundle_padding(), version)
                }
            }
            .map_err(|e| anyhow::anyhow!("Transaction size: {e}"))
        };
        let outputs = |kind| step.output_count_in_pool(kind) + step.change_count_in_pool(kind);
        let sapling = sapling_crypto::builder::BundleType::DEFAULT;
        let sapling_in = step.input_count_in_pool(PoolType::SAPLING);
        Ok(Self {
            transparent_inputs: step.transparent_inputs().len() + step.prior_step_inputs().len(),
            transparent_outputs: outputs(PoolType::Transparent),
            sapling_spends: sapling
                .num_spends(sapling_in)
                .map_err(|e| anyhow::anyhow!("Transaction size: {e}"))?,
            sapling_outputs: sapling
                .num_outputs(sapling_in, outputs(PoolType::SAPLING))
                .map_err(|e| anyhow::anyhow!("Transaction size: {e}"))?,
            orchard_actions: actions(orchard::ValuePool::Orchard, PoolType::ORCHARD)?,
            ironwood_actions: actions(orchard::ValuePool::Ironwood, PoolType::IRONWOOD)?,
        })
    }

    /// An upper bound on the serialized size.
    pub(crate) fn bytes(&self) -> usize {
        let mut bytes = HEADER
            + 6 * COUNT
            + self.transparent_inputs * TRANSPARENT_INPUT
            + self.transparent_outputs * TRANSPARENT_OUTPUT;
        if self.sapling_spends + self.sapling_outputs > 0 {
            bytes += SAPLING_FIXED
                + self.sapling_spends * SAPLING_SPEND
                + self.sapling_outputs * SAPLING_OUTPUT;
        }
        for actions in [self.orchard_actions, self.ironwood_actions] {
            if actions > 0 {
                bytes += ACTIONS_FIXED
                    + actions * ACTION
                    + COUNT
                    + orchard::Proof::expected_proof_size(actions);
            }
        }
        bytes
    }
}

/// The payment needs more inputs than one relayable transaction can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyNotes {
    pub inputs: usize,
    pub bytes: usize,
}

/// The apps match on this phrase to offer combining notes.
pub const TOO_MANY_NOTES: &str = "too many small notes";

impl fmt::Display for TooManyNotes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "This payment needs {} notes, {TOO_MANY_NOTES} for one transaction. \
             Combine your notes or send a smaller amount. Nothing was sent.",
            self.inputs
        )
    }
}

impl std::error::Error for TooManyNotes {}

/// Check every step of a proposal against the relay limit. Call before the
/// proposal can be signed: a refusal here leaves every note spendable.
pub(crate) fn ensure_relayable<F, N>(proposal: &Proposal<F, N>, params: &Network) -> Result<()> {
    let target = BlockHeight::from(proposal.min_target_height());
    for step in proposal.steps() {
        let bytes = Shape::of_step(step, params, target)?.bytes();
        if bytes > MAX_RELAY_BYTES {
            let inputs = step.transparent_inputs().len()
                + step.shielded_inputs().map_or(0, |s| s.notes().len());
            return Err(TooManyNotes { inputs, bytes }.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ironwood(actions: usize) -> usize {
        Shape {
            ironwood_actions: actions,
            ..Default::default()
        }
        .bytes()
    }

    #[test]
    fn a_payment_can_spend_78_notes() {
        assert!(ironwood(78) <= MAX_RELAY_BYTES);
        assert!(ironwood(79) > MAX_RELAY_BYTES);
        // Testnet d7f66297…: 121 notes, refused at 384,732 bytes.
        assert!((384_732..385_000).contains(&ironwood(121)));
    }

    #[test]
    fn both_action_bundles_count() {
        let one = Shape {
            ironwood_actions: 60,
            ..Default::default()
        };
        let both = Shape {
            orchard_actions: 60,
            ..one
        };
        assert!(one.bytes() <= MAX_RELAY_BYTES);
        assert!(both.bytes() > MAX_RELAY_BYTES);
    }

    #[test]
    fn the_refusal_names_the_phrase_the_apps_match() {
        let text = TooManyNotes {
            inputs: 120,
            bytes: 400_000,
        }
        .to_string();
        assert!(text.contains(TOO_MANY_NOTES));
        assert!(text.contains("120"));
        assert!(text.contains("Nothing was sent"));
    }
}
