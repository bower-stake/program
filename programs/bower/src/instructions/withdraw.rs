use anchor_lang::prelude::*;
use anchor_spl::token::{self, Mint, Token, TokenAccount};

use crate::kamino;
use crate::state::{Position, RewardVault, Vault, CLOCK_SYSVAR_ID, INSTRUCTIONS_SYSVAR_ID};
use crate::{RestakeError, Withdrawn};

/// Withdraw: debit the position's shares → redeem the same amount of kTokens
/// from the Kamino reserve → pay the user wSOL minus the withdrawal fee.
/// `min_sol_out` guards the amount the user actually receives, i.e. NET of
/// the fee (fixed 2026-10-18 — it previously checked the gross redemption, so
/// a floor the user expected to clear could still be missed by up to the fee).
///
/// Withdrawals are NEVER blocked by the pause — funds must always be
/// exitable (audit M-1). They are delayed `WITHDRAW_DELAY_SLOTS` after the
/// latest deposit (`Position::last_deposit_slot`). That window covers a
/// same-transaction flash loan and a Jito bundle: the bundle's later
/// transactions still see the deposit slot, so the withdraw reverts and
/// the whole bundle is dropped.
///
/// While a reward stream is live the reward config account is REQUIRED: the
/// checkpoint on the pre-withdrawal share count is what keeps the ledger's
/// per-share accounting exact (see rewards.rs).
pub fn handle_withdraw(ctx: Context<Withdraw>, shares: u64, min_sol_out: u64) -> Result<()> {
    require!(shares > 0, RestakeError::ZeroAmount);
    // Ledger circuit-breaker (see deposit.rs for the invariant argument).
    require!(
        ctx.accounts.vault_ctoken.amount >= ctx.accounts.vault.total_shares,
        RestakeError::LedgerInconsistent
    );

    let now_slot = crate::rewards::slot_from_clock(&ctx.accounts.clock.to_account_info())?;
    let total_shares_pre = ctx.accounts.vault.total_shares;
    let vault_key = ctx.accounts.vault.key();
    let stream_live = ctx.accounts.vault.reward_mint != Pubkey::default();
    let shares_before = ctx.accounts.position.shares;
    match ctx.accounts.reward_cfg.as_mut() {
        Some(cfg) => {
            require!(stream_live, RestakeError::NoRewardStream);
            require!(cfg.vault == vault_key, RestakeError::RewardConfigMismatch);
            require!(
                cfg.reward_mint == ctx.accounts.vault.reward_mint,
                RestakeError::RewardMintMismatch
            );
            crate::rewards::accrue(cfg, total_shares_pre, now_slot)?;
            crate::rewards::checkpoint_position(cfg, &mut ctx.accounts.position, shares_before)?;
        }
        None => require!(!stream_live, RestakeError::RewardCheckpointRequired),
    }

    // Overdraft is reported before the cooldown, so asking for more than the
    // position holds is still `InsufficientShares` even while a lock is active.
    require!(
        shares <= ctx.accounts.position.shares,
        RestakeError::InsufficientShares
    );
    require!(
        ctx.accounts.position.withdraw_delay_elapsed(now_slot)?,
        RestakeError::WithdrawDelayActive
    );
    require_keys_eq!(ctx.accounts.position.controller(), ctx.accounts.user.key());

    // Debit the position first — checked math doubles as the balance check.
    let position = &mut ctx.accounts.position;
    position.debit_shares(shares)?;

    let reserve_key = ctx.accounts.vault.kamino_reserve;
    let bump = ctx.accounts.vault.bump;
    let vault_signer: [&[u8]; 3] = [b"vault" as &[u8], reserve_key.as_ref(), &[bump]];
    let signer_seeds = [&vault_signer[..]];

    let pre_sol = ctx.accounts.vault_sol.amount;

    let redeem_amt = shares;

    // Redeem the kTokens from the Kamino reserve as the vault PDA
    // (the `owner` signer of the verified KLend layout).
    let vault_info = ctx.accounts.vault.to_account_info();
    let kamino_program_info = ctx.accounts.kamino_program.to_account_info();
    let vault_ctoken_info = ctx.accounts.vault_ctoken.to_account_info();
    let vault_sol_info = ctx.accounts.vault_sol.to_account_info();
    let sol_mint_info = ctx.accounts.sol_mint.to_account_info();
    let reserve_info = ctx.accounts.kamino_reserve.to_account_info();
    let reserve_liq_supply_info = ctx.accounts.reserve_liquidity_supply.to_account_info();
    let reserve_coll_mint_info = ctx.accounts.reserve_collateral_mint.to_account_info();
    let market_authority_info = ctx.accounts.lending_market_authority.to_account_info();
    let market_info = ctx.accounts.kamino_market.to_account_info();
    let token_program_info = ctx.accounts.token_program.to_account_info();
    let instruction_sysvar_info = ctx.accounts.instruction_sysvar.to_account_info();

    kamino::cpi_redeem_reserve_collateral(
        &kamino_program_info,
        &vault_info,
        &market_info,
        &reserve_info,
        &market_authority_info,
        &sol_mint_info,
        &reserve_coll_mint_info,
        &reserve_liq_supply_info,
        &vault_ctoken_info,
        &vault_sol_info,
        &token_program_info,
        &instruction_sysvar_info,
        redeem_amt,
        &signer_seeds,
    )?;

    ctx.accounts.vault_sol.reload()?;
    let redeemed = ctx
        .accounts
        .vault_sol
        .amount
        .checked_sub(pre_sol)
        .ok_or(RestakeError::Overflow)?;

    // Withdrawal fee (basis points of the redeemed amount), then pay out.
    let fee_bps = ctx.accounts.vault.withdraw_fee_bps as u128;
    let fee = ((redeemed as u128) * fee_bps / 10_000u128) as u64;
    let out = redeemed.checked_sub(fee).ok_or(RestakeError::Overflow)?;

    // Slippage floor applies to what the user takes home, net of the fee.
    require!(out >= min_sol_out, RestakeError::SlippageExceeded);

    // Pay the user first. The fee stays in `vault_sol` and is counted in
    // `pending_fees` until `collect_fees`. Transferring it here would revert
    // the whole exit when the treasury is frozen or is this same account —
    // the token program cannot mutably borrow one account twice.
    token::transfer(
        CpiContext::new_with_signer(
            ctx.accounts.token_program.key(),
            token::Transfer {
                authority: ctx.accounts.vault.to_account_info(),
                from: ctx.accounts.vault_sol.to_account_info(),
                to: ctx.accounts.user_sol.to_account_info(),
            },
            &signer_seeds,
        ),
        out,
    )?;

    let vault = &mut ctx.accounts.vault;
    vault.record_withdrawal(shares, fee)?;

    emit!(Withdrawn {
        user: ctx.accounts.user.key(),
        vault: vault_key,
        shares,
        sol_out: out,
        fee,
        total_shares: vault.total_shares,
    });

    Ok(())
}

#[derive(Accounts)]
pub struct Withdraw<'info> {
    pub user: Signer<'info>,

    #[account(
        mut,
        seeds = [b"position", vault.key().as_ref(), position_owner.key().as_ref()],
        bump = position.bump,
    )]
    pub position: Box<Account<'info, Position>>,
    /// CHECK: original position identity used only for PDA derivation.
    pub position_owner: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [b"vault", vault.kamino_reserve.as_ref()],
        bump = vault.bump,
        has_one = sol_mint,
        has_one = vault_sol,
        has_one = vault_ctoken,
        has_one = kamino_reserve,
    )]
    pub vault: Account<'info, Vault>,

    /// The reserve's liquidity mint — CPI-writable per the KLend layout.
    #[account(mut)]
    pub sol_mint: Account<'info, Mint>,

    #[account(mut, token::mint = sol_mint)]
    pub vault_sol: Account<'info, TokenAccount>,
    #[account(
        mut,
        constraint = vault_ctoken.mint == reserve_collateral_mint.key()
            @ RestakeError::CtokenMintMismatch
    )]
    pub vault_ctoken: Account<'info, TokenAccount>,

    #[account(mut, token::mint = sol_mint, token::authority = user)]
    pub user_sol: Account<'info, TokenAccount>,

    // ---- Kamino accounts, forwarded to the KLend CPI ----
    /// CHECK: address checked against the vault config.
    #[account(address = vault.kamino_program)]
    pub kamino_program: UncheckedAccount<'info>,
    /// CHECK: matched to the vault config via `has_one`; KLend validates the rest.
    #[account(mut)]
    pub kamino_reserve: UncheckedAccount<'info>,
    /// CHECK: address checked against the vault config.
    #[account(address = vault.kamino_market)]
    pub kamino_market: UncheckedAccount<'info>,
    /// CHECK: reserve's kToken mint, forwarded mutably to the KLend CPI.
    #[account(mut)]
    pub reserve_collateral_mint: UncheckedAccount<'info>,
    /// CHECK: reserve's liquidity vault, forwarded mutably to the KLend CPI.
    #[account(mut)]
    pub reserve_liquidity_supply: UncheckedAccount<'info>,
    /// CHECK: must be the genuine KLend market authority PDA —
    /// find_program_address(["lma", market], klend) per klend-sdk seeds.ts
    /// (verified against the live deployment 2026-10-18). KLend re-derives
    /// and validates it inside the CPI; this fails fast and keeps the
    /// account honest even if the CPI layout drifts.
    #[account(
        constraint = lending_market_authority.key()
            == Pubkey::find_program_address(
                &[b"lma", kamino_market.key().as_ref()],
                &kamino_program.key()
            ).0
            @ RestakeError::KaminoAccountInvalid
    )]
    pub lending_market_authority: UncheckedAccount<'info>,

    /// CHECK: canonical instructions sysvar, required by the KLend layout.
    #[account(address = INSTRUCTIONS_SYSVAR_ID)]
    pub instruction_sysvar: UncheckedAccount<'info>,
    /// CHECK: canonical clock sysvar; validated again in slot_from_clock.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,

    /// Required while a reward stream is live (rejected if omitted); must be
    /// omitted when no stream exists. Must be `mut` — without the flag the
    /// client marks it read-only and anchor silently drops the accrual write.
    #[account(mut)]
    pub reward_cfg: Option<Account<'info, RewardVault>>,
}
