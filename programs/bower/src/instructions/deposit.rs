use anchor_lang::prelude::*;
use anchor_spl::token::{self, Mint, Token, TokenAccount};

use crate::kamino;
use crate::state::{
    Position, RewardVault, Vault, CLOCK_SYSVAR_ID, INSTRUCTIONS_SYSVAR_ID,
    LAST_RESTART_SLOT_SYSVAR_ID,
};
use crate::{Deposited, RestakeError};

/// Deposit wSOL: pull from user → restake into the Kamino reserve → credit
/// the user's `Position` PDA with shares equal to the kTokens the vault
/// received. The share price rises as the reserve accrues lending interest —
/// no receipt token exists; the position account is the claim.
///
/// `min_shares_out` is the deposit-side slippage guard (audit L-2): pass the
/// share count expected at the current rate, or 0 to skip the check.
///
/// While a reward stream is live the reward config account is REQUIRED (and
/// must be omitted before one exists): the checkpoint on the pre-deposit
/// share count is what stops a late depositor from farming emissions accrued
/// before their shares existed. Making it advisory was a theft vector — the
/// omission is now rejected on-chain (fixed 2026-10-18).
pub fn handle_deposit(ctx: Context<Deposit>, amount: u64, min_shares_out: u64) -> Result<()> {
    // Pause is the TEMPORARILY CLOSED switch — the vault is waiting for an
    // audit: while paused, a deposit is accepted only into a position that
    // ALREADY holds shares. A share-less position (freshly `init_if_needed`-
    // created PDA born zeroed inside this very transaction and rolled back
    // with it, or any empty shell) reverts with `Paused` —
    // funding either would BEGIN a fresh stake, exactly what the pause shuts
    // down. Position holders keep depositing and, as always, withdrawing:
    // withdrawals are NEVER pausable — funds must always be exitable
    // (audit M-1).
    require!(
        !ctx.accounts.vault.paused || ctx.accounts.position.shares > 0,
        RestakeError::Paused
    );
    require!(amount > 0, RestakeError::ZeroAmount);
    // Ledger circuit-breaker: shares are minted/burned 1:1 with the vault's
    // kToken balance, so the balance can never legitimately fall below
    // total_shares (donations only push it above). Firing here means an
    // accounting bug or a compromised custodian — fail closed.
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

    // Includes `pending_fees`. The refund below is the balance above this, so
    // fees already sitting in the account are not returned to the depositor.
    let pre_sol = ctx.accounts.vault_sol.amount;
    let pre_ctoken = ctx.accounts.vault_ctoken.amount;

    // Owned signer seeds: never hold borrows into ctx.accounts across the
    // mutable reloads and CPIs below.
    let reserve_key = ctx.accounts.vault.kamino_reserve;
    let bump = ctx.accounts.vault.bump;
    let vault_signer: [&[u8]; 3] = [b"vault" as &[u8], reserve_key.as_ref(), &[bump]];
    let signer_seeds = [&vault_signer[..]];

    // 1. Pull wSOL from the user into the vault.
    token::transfer(
        CpiContext::new(
            ctx.accounts.token_program.key(),
            token::Transfer {
                authority: ctx.accounts.user.to_account_info(),
                from: ctx.accounts.user_sol.to_account_info(),
                to: ctx.accounts.vault_sol.to_account_info(),
            },
        ),
        amount,
    )?;

    // 2. Restake the wSOL into the Kamino reserve, signed by the vault PDA
    //    (the `owner` signer of the verified KLend layout).
    let vault_info = ctx.accounts.vault.to_account_info();
    let kamino_program_info = ctx.accounts.kamino_program.to_account_info();
    let vault_ctoken_info = ctx.accounts.vault_ctoken.to_account_info();
    let vault_sol_info = ctx.accounts.vault_sol.to_account_info();
    let sol_mint_info = ctx.accounts.sol_mint.to_account_info();
    let reserve_info = ctx.accounts.kamino_reserve.to_account_info();
    let reserve_coll_mint_info = ctx.accounts.reserve_collateral_mint.to_account_info();
    let reserve_liq_supply_info = ctx.accounts.reserve_liquidity_supply.to_account_info();
    let market_authority_info = ctx.accounts.lending_market_authority.to_account_info();
    let market_info = ctx.accounts.kamino_market.to_account_info();
    let token_program_info = ctx.accounts.token_program.to_account_info();
    let instruction_sysvar_info = ctx.accounts.instruction_sysvar.to_account_info();

    kamino::cpi_deposit_reserve_liquidity(
        &kamino_program_info,
        &vault_info,
        &reserve_info,
        &market_info,
        &market_authority_info,
        &sol_mint_info,
        &reserve_liq_supply_info,
        &reserve_coll_mint_info,
        &vault_sol_info,
        &vault_ctoken_info,
        &token_program_info,
        &instruction_sysvar_info,
        amount,
        &signer_seeds,
    )?;

    // 3. Credit shares 1:1 against the kTokens minted by the reserve.
    //    KLend can pull less wSOL than requested (it ceils the collateral and
    //    then floors back to liquidity). Reload before reading either balance:
    //    the token account's `amount` is a cache and is stale across CPIs.
    ctx.accounts.vault_sol.reload()?;
    ctx.accounts.vault_ctoken.reload()?;
    let minted = ctx
        .accounts
        .vault_ctoken
        .amount
        .checked_sub(pre_ctoken)
        .ok_or(RestakeError::Overflow)?;
    require!(minted > 0, RestakeError::ZeroMinted);
    require!(minted >= min_shares_out, RestakeError::SlippageExceeded);

    let leftover = ctx
        .accounts
        .vault_sol
        .amount
        .checked_sub(pre_sol)
        .ok_or(RestakeError::Overflow)?;
    if leftover > 0 {
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                token::Transfer {
                    to: ctx.accounts.user_sol.to_account_info(),
                    authority: ctx.accounts.vault.to_account_info(),
                    from: ctx.accounts.vault_sol.to_account_info(),
                },
                &signer_seeds,
            ),
            leftover,
        )?;
    }
    let sol_in = amount.checked_sub(leftover).ok_or(RestakeError::Overflow)?;

    let position = &mut ctx.accounts.position;
    position.note_deposit(now_slot);
    position.bump = ctx.bumps.position;
    position.sync_controller(ctx.accounts.user.key(), minted);
    position.credit_shares(minted)?;

    let vault = &mut ctx.accounts.vault;
    vault.credit_deposit(minted)?;

    emit!(Deposited {
        user: ctx.accounts.user.key(),
        vault: vault_key,
        sol_in,
        ctokens_minted: minted,
        total_shares: vault.total_shares,
    });

    Ok(())
}

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    /// The position receiving the funds. Its original identity may differ
    /// from the depositor when funding an existing position.
    #[account(
        init_if_needed,
        payer = user,
        space = 8 + Position::INIT_SPACE,
        seeds = [b"position", vault.key().as_ref(), position_owner.key().as_ref()],
        bump,
    )]
    pub position: Account<'info, Position>,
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
    /// CHECK: reserve's liquidity vault, forwarded mutably to the KLend CPI.
    #[account(mut)]
    pub reserve_liquidity_supply: UncheckedAccount<'info>,
    /// CHECK: reserve's kToken mint, forwarded mutably to the KLend CPI.
    #[account(mut)]
    pub reserve_collateral_mint: UncheckedAccount<'info>,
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
    /// CHECK: canonical LastRestartSlot sysvar.
    #[account(address = LAST_RESTART_SLOT_SYSVAR_ID)]
    pub last_restart_sysvar: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,

    /// Required while a reward stream is live (rejected if omitted); must be
    /// omitted when no stream exists. Must be `mut` — without the flag the
    /// client marks it read-only and anchor silently drops the accrual write.
    #[account(mut)]
    pub reward_cfg: Option<Account<'info, RewardVault>>,
}
