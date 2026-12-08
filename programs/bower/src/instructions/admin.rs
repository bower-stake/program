use anchor_lang::prelude::*;
use anchor_spl::token::{self, Token, TokenAccount};

use crate::state::{Vault, MAX_FEE_BPS};
use crate::RestakeError;

/// Admin: set the withdrawal fee (capped at MAX_FEE_BPS).
pub fn handle_set_withdraw_fee(ctx: Context<Admin>, withdraw_fee_bps: u16) -> Result<()> {
    require!(withdraw_fee_bps <= MAX_FEE_BPS, RestakeError::FeeTooHigh);
    ctx.accounts.vault.withdraw_fee_bps = withdraw_fee_bps;
    Ok(())
}

/// Admin: redirect the fee treasury. The vault's own wSOL account is rejected:
/// a withdrawal fee paid to that account is an SPL self-transfer, which the
/// token program cannot do, and it used to revert the user's exit.
pub fn handle_set_treasury(ctx: Context<AdminTreasury>) -> Result<()> {
    require!(
        ctx.accounts.new_treasury.key() != ctx.accounts.vault.vault_sol,
        RestakeError::TreasuryInvalid
    );
    ctx.accounts.vault.treasury = ctx.accounts.new_treasury.key();
    Ok(())
}

/// Admin: move withdrawal fees, accounted in `pending_fees` and held in
/// `vault_sol`, to the fee treasury. A bad treasury fails here, not in
/// `withdraw`.
pub fn handle_collect_fees(ctx: Context<CollectFees>) -> Result<()> {
    let fees = ctx.accounts.vault.pending_fees;
    require!(fees > 0, RestakeError::ZeroAmount);
    require!(
        ctx.accounts.vault_sol.amount >= fees,
        RestakeError::LedgerInconsistent
    );
    require!(
        ctx.accounts.treasury.key() != ctx.accounts.vault_sol.key(),
        RestakeError::TreasuryInvalid
    );

    let reserve_key = ctx.accounts.vault.kamino_reserve;
    let bump = ctx.accounts.vault.bump;
    let vault_signer: [&[u8]; 3] = [b"vault", reserve_key.as_ref(), &[bump]];

    token::transfer(
        CpiContext::new_with_signer(
            ctx.accounts.token_program.key(),
            token::Transfer {
                authority: ctx.accounts.vault.to_account_info(),
                from: ctx.accounts.vault_sol.to_account_info(),
                to: ctx.accounts.treasury.to_account_info(),
            },
            &[&vault_signer[..]],
        ),
        fees,
    )?;
    ctx.accounts.vault.pending_fees = 0;
    Ok(())
}

/// Admin: send wSOL above `pending_fees` to the fee treasury, and kTokens
/// above `total_shares` to an admin token account. Transfers only — surplus
/// kTokens are not redeemed through KLend. Donations and KLend rounding dust
/// that the deposit path did not refund land here.
pub fn handle_sweep_surplus(ctx: Context<SweepSurplus>) -> Result<()> {
    let sol_surplus = ctx
        .accounts
        .vault_sol
        .amount
        .checked_sub(ctx.accounts.vault.pending_fees)
        .ok_or(RestakeError::LedgerInconsistent)?;
    let ctoken_surplus = ctx
        .accounts
        .vault_ctoken
        .amount
        .checked_sub(ctx.accounts.vault.total_shares)
        .ok_or(RestakeError::LedgerInconsistent)?;
    require!(
        sol_surplus > 0 || ctoken_surplus > 0,
        RestakeError::NothingToSweep
    );

    let reserve_key = ctx.accounts.vault.kamino_reserve;
    let bump = ctx.accounts.vault.bump;
    let vault_signer: [&[u8]; 3] = [b"vault", reserve_key.as_ref(), &[bump]];
    let signer_seeds = [&vault_signer[..]];

    if sol_surplus > 0 {
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                token::Transfer {
                    to: ctx.accounts.treasury.to_account_info(),
                    authority: ctx.accounts.vault.to_account_info(),
                    from: ctx.accounts.vault_sol.to_account_info(),
                },
                &signer_seeds,
            ),
            sol_surplus,
        )?;
    }
    if ctoken_surplus > 0 {
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                token::Transfer {
                    authority: ctx.accounts.vault.to_account_info(),
                    to: ctx.accounts.admin_ctoken.to_account_info(),
                    from: ctx.accounts.vault_ctoken.to_account_info(),
                },
                &signer_seeds,
            ),
            ctoken_surplus,
        )?;
    }
    Ok(())
}

/// Admin: pause = TEMPORARILY CLOSED, waiting for an audit. While paused the
/// vault accepts deposits only into positions that already hold shares; every
/// deposit into a share-less (new or drained) position reverts with `Paused`,
/// and withdrawals are never pausable — funds must always be exitable
/// (audit M-1).
pub fn handle_pause(ctx: Context<Admin>, paused: bool) -> Result<()> {
    ctx.accounts.vault.paused = paused;
    Ok(())
}

/// Admin: enable/disable the direct reward operations (`add_rewards`,
/// `grant_rewards`). They ship disabled; this is the only switch. Toggling
/// mid-flight is safe — the handlers are stateless gates, and everything
/// they booked (treasury balance, granted pending) is ordinary reward-pool
/// state.
pub fn handle_set_reward_ops_disabled(ctx: Context<Admin>, disabled: bool) -> Result<()> {
    ctx.accounts.vault.reward_ops_disabled = disabled;
    Ok(())
}

/// Step 1 of the two-step authority handover (audit M-2): the current
/// authority proposes a successor. Takes effect only when the successor
/// calls `accept_authority`.
pub fn handle_propose_authority(ctx: Context<Admin>, new_authority: Pubkey) -> Result<()> {
    ctx.accounts.vault.pending_authority = new_authority;
    Ok(())
}

/// Step 2: the proposed key accepts, completing the handover.
pub fn handle_accept_authority(ctx: Context<AcceptAuthority>) -> Result<()> {
    let vault = &mut ctx.accounts.vault;
    vault.pending_authority = Pubkey::default();
    vault.authority = ctx.accounts.authority.key();
    Ok(())
}

#[derive(Accounts)]
pub struct Admin<'info> {
    pub authority: Signer<'info>,

    #[account(mut, has_one = authority)]
    pub vault: Account<'info, Vault>,
}

#[derive(Accounts)]
pub struct AcceptAuthority<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(
        mut,
        constraint = vault.pending_authority == authority.key()
            @ RestakeError::NotPendingAuthority
    )]
    pub vault: Account<'info, Vault>,
}

#[derive(Accounts)]
pub struct AdminTreasury<'info> {
    pub authority: Signer<'info>,

    #[account(mut, has_one = authority)]
    pub vault: Account<'info, Vault>,

    /// New fee destination; must be a wSOL token account, and not `vault_sol`.
    #[account(token::mint = vault.sol_mint)]
    pub new_treasury: Account<'info, TokenAccount>,
}

#[derive(Accounts)]
pub struct CollectFees<'info> {
    pub authority: Signer<'info>,

    #[account(mut, has_one = authority, has_one = treasury, has_one = vault_sol)]
    pub vault: Account<'info, Vault>,

    #[account(mut, token::mint = vault.sol_mint)]
    pub vault_sol: Account<'info, TokenAccount>,

    #[account(mut, token::mint = vault.sol_mint)]
    pub treasury: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct SweepSurplus<'info> {
    pub authority: Signer<'info>,

    #[account(
        has_one = authority,
        has_one = treasury,
        has_one = vault_sol,
        has_one = vault_ctoken,
    )]
    pub vault: Account<'info, Vault>,

    #[account(mut, token::mint = vault.sol_mint)]
    pub vault_sol: Account<'info, TokenAccount>,

    #[account(mut)]
    pub vault_ctoken: Account<'info, TokenAccount>,

    #[account(mut, token::mint = vault.sol_mint)]
    pub treasury: Account<'info, TokenAccount>,

    /// Admin's kToken account. Mint-checked against the vault's kToken
    /// account; a self-transfer (passing `vault_ctoken` here) fails in the
    /// token program and rolls the instruction back.
    #[account(mut, token::mint = vault_ctoken.mint)]
    pub admin_ctoken: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}
