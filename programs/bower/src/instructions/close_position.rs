use anchor_lang::prelude::*;
use anchor_spl::token::TokenAccount;

use crate::state::{Position, RewardVault, Vault};
use crate::RestakeError;

/// Close an emptied position and refund the rent to the user. Requires all
/// shares withdrawn and rewards claimed.
///
/// Escape hatch (fixed 2026-10-18): `pending_rewards` may be forgiven when
/// the reward treasury is provably EMPTY — an unfunded/died stream must not
/// lock the rent forever. While the treasury holds anything, pending rewards
/// are still payable and the position must be claimed, not abandoned.
pub fn handle_close_position(ctx: Context<ClosePosition>) -> Result<()> {
    if ctx.accounts.position.pending_rewards > 0 {
        let cfg = ctx
            .accounts
            .reward_cfg
            .as_mut()
            .ok_or(RestakeError::MalformedRewardAccounts)?;
        require!(
            cfg.vault == ctx.accounts.vault.key(),
            RestakeError::RewardConfigMismatch
        );
        let treasury = ctx
            .accounts
            .reward_treasury
            .as_ref()
            .ok_or(RestakeError::MalformedRewardAccounts)?;
        require!(
            treasury.key() == cfg.reward_treasury,
            RestakeError::MalformedRewardAccounts
        );
        require!(
            treasury.amount == 0,
            RestakeError::PositionNotEmpty // still payable: claim, don't abandon
        );

        let cfg = ctx.accounts.reward_cfg.as_mut().unwrap();
        let forgiven = ctx.accounts.position.pending_rewards;
        ctx.accounts.position.pending_rewards = 0;
        // Same subtraction as a claim. Saturating would let a later recover
        // treat forgiven tokens as surplus.
        cfg.total_pending = cfg
            .total_pending
            .checked_sub(forgiven)
            .ok_or(RestakeError::Overflow)?;
        cfg.emitted_liability = cfg
            .emitted_liability
            .checked_sub(forgiven)
            .ok_or(RestakeError::Overflow)?;
    }
    Ok(())
}

#[derive(Accounts)]
pub struct ClosePosition<'info> {
    /// Receives the position's rent back.
    #[account(mut)]
    pub user: Signer<'info>,

    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        close = user,
        seeds = [b"position", vault.key().as_ref(), position_owner.key().as_ref()],
        bump = position.bump,
        constraint = position.owner == user.key(),
        constraint = position.shares == 0 @ RestakeError::PositionNotEmpty,
    )]
    pub position: Account<'info, Position>,
    /// CHECK: original position identity used only for PDA derivation.
    pub position_owner: UncheckedAccount<'info>,

    /// Optional pair: required only when forgiving unpayable pending rewards
    /// (the config records the forgiveness in `total_pending` and
    /// `emitted_liability`; the treasury account proves there is nothing
    /// left to pay with).
    #[account(mut)]
    pub reward_cfg: Option<Account<'info, RewardVault>>,
    pub reward_treasury: Option<Account<'info, TokenAccount>>,
}
