//! Reward accrual (Synthetix-style) shared by the reward instructions and the
//! deposit/withdraw checkpoints.
//!
//! Timing comes from the clock sysvar account passed by the client; the slot
//! is the first 8 bytes of its data (a layout that has never changed). The
//! checkpoint on deposit/withdraw uses the position's share count from
//! *before* the balance change, so a late depositor only earns emissions from
//! their checkpoint onward — no retroactive farming.
//!
//! One reward stream per vault (enforced by `Vault.reward_mint`). The config
//! account is an optional ctx account on deposit/withdraw only because it
//! cannot exist before `initialize_reward` — once the stream is live it is
//! REQUIRED, and the handlers reject its omission, so every share-count
//! change is checkpointed (it must be a real ctx account — a detached
//! `Account::try_from` copy would silently discard the writes).
//!
//! Accrual never panics. A chunk whose scaled index cannot be represented
//! freezes the stream and is dropped, so a withdrawal that has to checkpoint
//! cannot be stuck. `emitted_liability` records what shareholders are owed
//! for index growth that did fit, including positions nobody has checkpointed.

use anchor_lang::prelude::*;

use crate::state::{Position, RewardVault, REWARD_SCALE};
use crate::RestakeError;

/// Slot stored in the first 8 bytes of the clock sysvar's data. The account
/// must be the canonical clock sysvar (audit H-1) — a fake account could
/// otherwise fast-forward or permanently freeze the emissions accumulator.
pub fn slot_from_clock(ai: &AccountInfo) -> Result<u64> {
    require!(
        ai.key() == crate::state::CLOCK_SYSVAR_ID,
        RestakeError::ClockSysvarInvalid
    );
    let data = ai.try_borrow_data().map_err(|_| RestakeError::MalformedRewardAccounts)?;
    require!(data.len() >= 8, RestakeError::MalformedRewardAccounts);
    Ok(u64::from_le_bytes(data[..8].try_into().unwrap()))
}

/// Advance the global accumulator to `now_slot`. Freezes at
/// `emissions_until_slot`; no accrual while there are zero shares (nobody is
/// owed, and a later depositor must not inherit the idle gap).
///
/// On an unrepresentable chunk the stream is stopped (`emissions_per_slot = 0`,
/// window closed at the last successful slot) and `last_update_slot` still
/// advances, so the same gap is not retried and the instruction returns `Ok`.
/// `set_emissions` overwrites the rate after this returns, which is how an
/// admin turns a frozen stream back on; a withdraw's freeze sticks.
pub fn accrue(cfg: &mut RewardVault, total_shares: u64, now_slot: u64) -> Result<()> {
    let end = now_slot.min(cfg.emissions_until_slot);
    let start = cfg.last_update_slot.min(end);
    let dt = end.saturating_sub(start);

    if total_shares > 0 && dt > 0 && cfg.emissions_per_slot > 0 {
        // `dt` and the rate are both u64, so the product always fits in u128.
        let emitted = (dt as u128) * (cfg.emissions_per_slot as u128);
        match accrual_update(cfg, total_shares, emitted) {
            Some((index, liability)) => {
                cfg.per_share_stored = index;
                cfg.emitted_liability = liability;
            }
            None => {
                cfg.emissions_per_slot = 0;
                // `start` is the last slot already reflected in the index.
                // Computed above, before this assignment.
                cfg.emissions_until_slot = start;
            }
        }
    }
    cfg.last_update_slot = cfg.last_update_slot.max(end);
    Ok(())
}

/// Index and liability after folding `emitted` tokens into `cfg`.
/// `None` means the chunk cannot be represented and must be dropped.
///
/// Liability grows by the raw emission, not by `floor(shares * delta / SCALE)`.
/// A later checkpoint of several intervals uses `floor(shares * sum(delta) / SCALE)`,
/// which can exceed the sum of the per-interval floors by a few raw units.
/// Charging the raw amount keeps that claim inside the liability. Whatever
/// no checkpoint can reach stays there and is not recoverable.
fn accrual_update(cfg: &RewardVault, total_shares: u64, emitted: u128) -> Option<(u128, u128)> {
    let delta = scaled_index_delta(emitted, total_shares as u128)?;
    let index = cfg.per_share_stored.checked_add(delta)?;
    let liability = cfg.emitted_liability.checked_add(emitted)?;
    Some((index, liability))
}

/// `floor(emitted * REWARD_SCALE / total_shares)`.
///
/// `whole * REWARD_SCALE` is the product that can exceed u128. The remainder
/// cannot: `rem < total_shares` and the share count fits in u64, so
/// `rem * REWARD_SCALE < u128::MAX`.
fn scaled_index_delta(emitted: u128, total_shares: u128) -> Option<u128> {
    if total_shares == 0 {
        return Some(0);
    }
    let whole = emitted / total_shares;
    let rem = emitted % total_shares;
    let scaled_whole = whole.checked_mul(REWARD_SCALE)?;
    let scaled_rem = rem.checked_mul(REWARD_SCALE)? / total_shares;
    scaled_whole.checked_add(scaled_rem)
}

/// `floor(shares * delta / REWARD_SCALE)`.
///
/// `shares * frac` always fits (`frac < REWARD_SCALE` and
/// `u64::MAX * REWARD_SCALE < u128::MAX`). `shares * whole` returns `None`
/// when that intermediate cannot be represented; accrual refuses to grow
/// the index that far, so a checkpoint of shares that were in the pool does
/// not hit it.
fn tokens_owed(shares: u64, delta: u128) -> Option<u128> {
    if shares == 0 || delta == 0 {
        return Some(0);
    }
    let whole = delta / REWARD_SCALE;
    let frac = delta % REWARD_SCALE;
    let from_whole = (shares as u128).checked_mul(whole)?;
    let from_frac = (shares as u128).checked_mul(frac)? / REWARD_SCALE;
    from_whole.checked_add(from_frac)
}

/// Move the position's pending rewards up to the current accumulator, then
/// pin it. `shares_before` must be the share count from before any change.
/// The earned amount grows `total_pending` (the checkpointed subset of
/// `emitted_liability`). Liability itself is recorded in `accrue`, so a
/// position nobody has touched is still owed.
pub fn checkpoint_position(
    cfg: &mut RewardVault,
    position: &mut Position,
    shares_before: u64,
) -> Result<()> {
    let delta = cfg
        .per_share_stored
        .checked_sub(position.reward_per_share_paid)
        .ok_or(RestakeError::Overflow)?;
    let earned = tokens_owed(shares_before, delta).ok_or(RestakeError::Overflow)?;
    position.pending_rewards = position
        .pending_rewards
        .checked_add(earned)
        .ok_or(RestakeError::Overflow)?;
    cfg.total_pending = cfg
        .total_pending
        .checked_add(earned)
        .ok_or(RestakeError::Overflow)?;
    position.reward_per_share_paid = cfg.per_share_stored;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Position, RewardVault, MAX_EMISSIONS_PER_SLOT, REWARD_SCALE};
    use anchor_lang::prelude::Pubkey;

    fn fresh() -> RewardVault {
        RewardVault {
            vault: Pubkey::default(),
            reward_mint: Pubkey::default(),
            reward_treasury: Pubkey::default(),
            emissions_per_slot: 0,
            emissions_until_slot: 0,
            last_update_slot: 0,
            per_share_stored: 0,
            total_pending: 0,
            emitted_liability: 0,
            bump: 0,
        }
    }

    fn position_with(shares: u64) -> Position {
        Position {
            owner: Pubkey::default(),
            shares,
            reward_per_share_paid: 0,
            pending_rewards: 0,
            last_deposit_slot: 0,
            bump: 0,
        }
    }

    #[test]
    fn huge_idle_gap_freezes_instead_of_panicking() {
        let mut cfg = fresh();
        cfg.emissions_per_slot = MAX_EMISSIONS_PER_SLOT;
        cfg.emissions_until_slot = u64::MAX;

        // One slot at the cap: 1e12 * 1e18 = 1e30, which fits. One share is
        // owed the whole emission.
        accrue(&mut cfg, 1, 1).unwrap();
        assert_eq!(cfg.per_share_stored, 1_000_000_000_000u128 * REWARD_SCALE);
        assert_eq!(cfg.emitted_liability, 1_000_000_000_000);
        assert_eq!(cfg.last_update_slot, 1);
        assert_eq!(cfg.emissions_per_slot, MAX_EMISSIONS_PER_SLOT);

        // dt = 499_999_999 at 1e12/slot emits ~5e20. whole * SCALE exceeds
        // u128::MAX (~3.4e38). Must return Ok and drop the chunk.
        let index = cfg.per_share_stored;
        accrue(&mut cfg, 1, 500_000_000).unwrap();
        assert_eq!(cfg.emissions_per_slot, 0);
        assert_eq!(cfg.emissions_until_slot, 1);
        assert_eq!(cfg.last_update_slot, 500_000_000);
        assert_eq!(cfg.per_share_stored, index);
        assert_eq!(cfg.emitted_liability, 1_000_000_000_000);

        // The dropped gap is not retried.
        accrue(&mut cfg, 1, 500_000_001).unwrap();
        assert_eq!(cfg.per_share_stored, index);
        assert_eq!(cfg.emitted_liability, 1_000_000_000_000);
        assert_eq!(cfg.emissions_per_slot, 0);
        assert_eq!(cfg.last_update_slot, 500_000_000);
    }

    #[test]
    fn liability_tracks_uncheckpointed_emissions() {
        let mut cfg = fresh();
        cfg.emissions_per_slot = 1000;
        cfg.emissions_until_slot = u64::MAX;

        // 5 slots * 1000 across 10 shares is exact, so the raw emission and
        // the later checkpoint are both 5000. Nothing has been checkpointed yet.
        accrue(&mut cfg, 10, 5).unwrap();
        assert_eq!(cfg.emitted_liability, 5000);
        assert_eq!(cfg.total_pending, 0);
        assert_eq!(cfg.per_share_stored, 500 * REWARD_SCALE);

        let mut position = position_with(10);
        checkpoint_position(&mut cfg, &mut position, 10).unwrap();
        assert_eq!(position.pending_rewards, 5000);
        assert_eq!(cfg.total_pending, 5000);
        // Checkpoint moves the debt into total_pending; it does not add it again.
        assert_eq!(cfg.emitted_liability, 5000);
    }

    #[test]
    fn combined_checkpoint_stays_inside_raw_liability() {
        // 3 shares, 1 token per slot. Each slot's per-share floor is 0, but
        // two slots checkpointed together pay 1. Liability must cover that 1.
        let mut cfg = fresh();
        cfg.emissions_per_slot = 1;
        cfg.emissions_until_slot = u64::MAX;

        accrue(&mut cfg, 3, 1).unwrap();
        accrue(&mut cfg, 3, 2).unwrap();
        assert_eq!(cfg.emitted_liability, 2);

        let mut position = position_with(3);
        checkpoint_position(&mut cfg, &mut position, 3).unwrap();
        assert_eq!(position.pending_rewards, 1);
        assert!(position.pending_rewards <= cfg.emitted_liability);
    }

    #[test]
    fn zero_shares_do_not_create_liability() {
        let mut cfg = fresh();
        cfg.emissions_per_slot = 1000;
        cfg.emissions_until_slot = u64::MAX;

        accrue(&mut cfg, 0, 5).unwrap();
        assert_eq!(cfg.emitted_liability, 0);
        assert_eq!(cfg.per_share_stored, 0);
        assert_eq!(cfg.last_update_slot, 5);
        assert_eq!(cfg.emissions_per_slot, 1000);
    }
}
