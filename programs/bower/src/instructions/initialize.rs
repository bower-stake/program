use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::state::{Vault, ALLOWED_INITIALIZER, KLEND_MAINNET_PROGRAM, MAX_FEE_BPS};
use crate::RestakeError;

pub fn handle_initialize(ctx: Context<Initialize>, withdraw_fee_bps: u16) -> Result<()> {
    // The vault PDA is deterministic, so a permissionless `initialize` is
    // front-runnable — the first lander would seize authority of the
    // canonical vault for this reserve. Only the designated deployer may
    // initialize (they become the vault authority).
    require!(
        ctx.accounts.payer.key() == ALLOWED_INITIALIZER,
        RestakeError::UnauthorizedInitializer
    );
    // Defense-in-depth (audit I-2, closed 2026-10-18): the vault may only
    // CPI into the canonical mainnet KLend program. A fake "KLend" would
    // fully control the vault's mint/redeem accounting; the executable check
    // alone allowed any deployed program.
    require!(
        ctx.accounts.kamino_program.key() == KLEND_MAINNET_PROGRAM,
        RestakeError::KaminoProgramInvalid
    );
    require!(
        ctx.accounts.kamino_program.executable,
        RestakeError::KaminoProgramInvalid
    );
    require!(withdraw_fee_bps <= MAX_FEE_BPS, RestakeError::FeeTooHigh);
    // The reserve's kToken mint must not be the deposited wSOL itself.
    require!(
        ctx.accounts.reserve_collateral_mint.key() != ctx.accounts.sol_mint.key(),
        RestakeError::CollateralMintInvalid
    );
    // Reserve and market must be real KLend-owned data accounts, not
    // arbitrary keys the initializer pointed at.
    require!(
        ctx.accounts.kamino_reserve.owner == &ctx.accounts.kamino_program.key(),
        RestakeError::KaminoAccountInvalid
    );
    require!(
        ctx.accounts.kamino_market.owner == &ctx.accounts.kamino_program.key(),
        RestakeError::KaminoAccountInvalid
    );
    // Paying the withdrawal fee into the vault's own wSOL account is an SPL
    // self-transfer. Reject it at init so a later fee cannot brick exits.
    require!(
        ctx.accounts.treasury.key() != ctx.accounts.vault_sol.key(),
        RestakeError::TreasuryInvalid
    );

    let vault = &mut ctx.accounts.vault;
    vault.sol_mint = ctx.accounts.sol_mint.key();
    vault.authority = ctx.accounts.payer.key();
    vault.kamino_program = ctx.accounts.kamino_program.key();
    vault.kamino_reserve = ctx.accounts.kamino_reserve.key();
    vault.kamino_market = ctx.accounts.kamino_market.key();
    vault.vault_ctoken = ctx.accounts.vault_ctoken.key();
    vault.vault_sol = ctx.accounts.vault_sol.key();
    vault.treasury = ctx.accounts.treasury.key();
    vault.reward_mint = Pubkey::default(); // no reward stream yet
    vault.withdraw_fee_bps = withdraw_fee_bps;
    vault.total_shares = 0;
    vault.paused = false;
    vault.pending_fees = 0;
    vault.reward_ops_disabled = true; // add/grant rewards ship disabled for now
    vault.pending_authority = Pubkey::default();
    vault.bump = ctx.bumps.vault;
    Ok(())
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,

    #[account(
        init,
        payer = payer,
        space = 8 + Vault::INIT_SPACE,
        seeds = [b"vault", kamino_reserve.key().as_ref()],
        bump,
    )]
    pub vault: Account<'info, Vault>,

    #[account(mut)]
    pub sol_mint: Account<'info, Mint>,

    /// The reserve's liquidity mint must be exactly the wSOL mint the deployer
    /// chose — this is what keeps the vault ↔ reserve pairing honest.
    #[account(
        constraint = reserve_liquidity_mint.key() == sol_mint.key()
            @ RestakeError::WrongReserveMint
    )]
    pub reserve_liquidity_mint: Account<'info, Mint>,

    #[account(
        init,
        payer = payer,
        token::mint = sol_mint,
        token::authority = vault,
        seeds = [b"sol", vault.key().as_ref()],
        bump,
    )]
    pub vault_sol: Account<'info, TokenAccount>,

    #[account(
        init,
        payer = payer,
        token::mint = reserve_collateral_mint,
        token::authority = vault,
        seeds = [b"ctoken", vault.key().as_ref()],
        bump,
    )]
    pub vault_ctoken: Account<'info, TokenAccount>,

    /// Kamino kToken mint of the target reserve.
    pub reserve_collateral_mint: Account<'info, Mint>,

    /// CHECK: read-only reference; its key is stored in the Vault.
    pub kamino_reserve: UncheckedAccount<'info>,
    /// CHECK: read-only reference; its key is stored in the Vault.
    pub kamino_market: UncheckedAccount<'info>,
    /// CHECK: checked executable in the handler; its key is stored in the Vault.
    pub kamino_program: UncheckedAccount<'info>,

    /// wSOL token account receiving withdrawal fees.
    #[account(mut, token::mint = sol_mint)]
    pub treasury: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}
