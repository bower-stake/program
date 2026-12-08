use anchor_lang::prelude::*;
use anchor_lang::solana_program::program_option::COption;
use anchor_spl::token::{self, Mint, Token, TokenAccount};

use crate::rewards::{accrue, checkpoint_position, slot_from_clock};
use crate::state::{Position, RewardVault, Vault, CLOCK_SYSVAR_ID, MAX_EMISSIONS_PER_SLOT};
use crate::RestakeError;

/// Admin: create the emission config + treasury for the vault's reward token.
/// Single stream per vault, pinned on-chain via `Vault.reward_mint` — this is
/// also what makes the deposit/withdraw checkpoint enforcement possible
/// (deposit/withdraw carry one config account; a second stream would leave
/// the other stream's checkpoints advisory again).
pub fn handle_initialize_reward(
    ctx: Context<InitializeReward>,
    emissions_per_slot: u64,
    emissions_until_slot: u64,
) -> Result<()> {
    let now = slot_from_clock(&ctx.accounts.clock.to_account_info())?;
    require!(
        emissions_until_slot > now,
        RestakeError::EmissionsWindowInvalid
    );
    // A zero rate would pin `vault.reward_mint` on a stream that pays
    // nothing — checkpoints become mandatory on every deposit/withdraw
    // forever, and no instruction can ever reset the mint, so the vault's
    // reward capability would be bricked. Refuse it at creation.
    require!(emissions_per_slot > 0, RestakeError::EmissionsRateZero);
    require!(
        emissions_per_slot <= MAX_EMISSIONS_PER_SLOT,
        RestakeError::EmissionsCapExceeded
    );
    require!(
        ctx.accounts.reward_mint.key() != ctx.accounts.vault.sol_mint,
        RestakeError::RewardMintNotAllowed
    );
    require!(
        ctx.accounts.vault.reward_mint == Pubkey::default(),
        RestakeError::RewardStreamExists
    );

    let cfg = &mut ctx.accounts.reward_cfg;
    cfg.reward_mint = ctx.accounts.reward_mint.key();
    cfg.vault = ctx.accounts.vault.key();
    cfg.emissions_per_slot = emissions_per_slot;
    cfg.reward_treasury = ctx.accounts.reward_treasury.key();
    cfg.emissions_until_slot = emissions_until_slot;
    cfg.last_update_slot = now;
    cfg.total_pending = 0;
    cfg.per_share_stored = 0;
    cfg.bump = ctx.bumps.reward_cfg;
    cfg.emitted_liability = 0;
    ctx.accounts.vault.reward_mint = ctx.accounts.reward_mint.key();
    Ok(())
}

/// Admin: change the emission rate/window. Emits from the current slot.
pub fn handle_set_emissions(
    ctx: Context<SetEmissions>,
    emissions_per_slot: u64,
    emissions_until_slot: u64,
) -> Result<()> {
    let now = slot_from_clock(&ctx.accounts.clock.to_account_info())?;
    require!(
        emissions_until_slot > now,
        RestakeError::EmissionsWindowInvalid
    );
    require!(
        emissions_per_slot <= MAX_EMISSIONS_PER_SLOT,
        RestakeError::EmissionsCapExceeded
    );

    let cfg = &mut ctx.accounts.reward_cfg;
    accrue(cfg, ctx.accounts.vault.total_shares, now)?;
    cfg.last_update_slot = now;
    cfg.emissions_until_slot = emissions_until_slot;
    cfg.emissions_per_slot = emissions_per_slot;
    Ok(())
}

/// Anyone: top up the reward treasury (or donate to the pool).
pub fn handle_fund_rewards(ctx: Context<FundRewards>, amount: u64) -> Result<()> {
    require!(amount > 0, RestakeError::ZeroAmount);
    token::transfer(
        CpiContext::new(
            ctx.accounts.token_program.key(),
            token::Transfer {
                to: ctx.accounts.reward_treasury.to_account_info(),
                from: ctx.accounts.funder_reward_ata.to_account_info(),
                authority: ctx.accounts.funder.to_account_info(),
            },
        ),
        amount,
    )
}

/// User: accrue and claim everything owed on their position.
///
/// Pays at most what the treasury holds: an underfunded stream pays partial
/// and the ledger keeps the remainder owed, instead of the all-or-nothing
/// transfer bricking the claim once the treasury runs dry.
pub fn handle_claim_rewards(ctx: Context<ClaimRewards>) -> Result<()> {
    let now = slot_from_clock(&ctx.accounts.clock.to_account_info())?;

    {
        let cfg = &mut ctx.accounts.reward_cfg;
        let shares = ctx.accounts.position.shares;
        accrue(cfg, ctx.accounts.vault.total_shares, now)?;
        checkpoint_position(cfg, &mut ctx.accounts.position, shares)?;
    }

    let pending = ctx.accounts.position.pending_rewards;
    let payable = pending.min(ctx.accounts.reward_treasury.amount as u128);
    let amount = u64::try_from(payable).map_err(|_| RestakeError::Overflow)?;
    require!(amount > 0, RestakeError::NothingToClaim);

    let vault_seeds = [
        b"vault" as &[u8],
        ctx.accounts.vault.kamino_reserve.as_ref(),
        &[ctx.accounts.vault.bump],
    ];
    token::transfer(
        CpiContext::new_with_signer(
            ctx.accounts.token_program.key(),
            token::Transfer {
                authority: ctx.accounts.vault.to_account_info(),
                to: ctx.accounts.user_reward_ata.to_account_info(),
                from: ctx.accounts.reward_treasury.to_account_info(),
            },
            &[&vault_seeds[..]],
        ),
        amount,
    )?;

    ctx.accounts.position.pending_rewards = pending - payable;
    let cfg = &mut ctx.accounts.reward_cfg;
    cfg.emitted_liability = cfg
        .emitted_liability
        .checked_sub(payable)
        .ok_or(RestakeError::Overflow)?;
    cfg.total_pending = cfg
        .total_pending
        .checked_sub(payable)
        .ok_or(RestakeError::Overflow)?;

    emit!(RewardsClaimed {
        user: ctx.accounts.user.key(),
        vault: ctx.accounts.vault.key(),
        reward_mint: ctx.accounts.reward_mint.key(),
        amount,
    });
    Ok(())
}

/// Admin: reclaim reward tokens beyond what the stream still owes — only
/// once the emission window has expired (audit L-3). Accrues through the
/// end of the window first, then pays only the surplus over
/// `emitted_liability`, which includes emissions no position has
/// checkpointed yet. Checkpointed rewards stay payable (this used to sweep
/// the entire balance, and a later revision still ignored uncheckpointed
/// index growth).
pub fn handle_recover_rewards(ctx: Context<RecoverRewards>) -> Result<()> {
    let now = slot_from_clock(&ctx.accounts.clock.to_account_info())?;
    require!(
        now >= ctx.accounts.reward_cfg.emissions_until_slot,
        RestakeError::WindowActive
    );
    accrue(
        &mut ctx.accounts.reward_cfg,
        ctx.accounts.vault.total_shares,
        now,
    )?;

    let surplus = (ctx.accounts.reward_treasury.amount as u128)
        .checked_sub(ctx.accounts.reward_cfg.emitted_liability)
        .ok_or(RestakeError::NothingToRecover)?;
    let amount = u64::try_from(surplus).map_err(|_| RestakeError::Overflow)?;
    require!(amount > 0, RestakeError::NothingToRecover);

    let vault_seeds = [
        b"vault" as &[u8],
        ctx.accounts.vault.kamino_reserve.as_ref(),
        &[ctx.accounts.vault.bump],
    ];
    token::transfer(
        CpiContext::new_with_signer(
            ctx.accounts.token_program.key(),
            token::Transfer {
                to: ctx.accounts.admin_reward_ata.to_account_info(),
                authority: ctx.accounts.vault.to_account_info(),
                from: ctx.accounts.reward_treasury.to_account_info(),
            },
            &[&vault_seeds[..]],
        ),
        amount,
    )?;

    emit!(RewardsRecovered {
        vault: ctx.accounts.vault.key(),
        reward_mint: ctx.accounts.reward_mint.key(),
        amount,
    });
    Ok(())
}

/// Reward mint authority: fund the pool by minting reward tokens straight
/// into the reward treasury, as an incentive provider would. Real, workable
/// path — but gated on `Vault.reward_ops_disabled`, which ships `true`
/// (disabled for now); the vault authority can open it later with
/// `set_reward_ops_disabled(false)`. No extra power over a direct SPL mint
/// into the treasury — this is the one-instruction convenience.
pub fn handle_add_rewards(ctx: Context<AddRewards>, amount: u64) -> Result<()> {
    require!(amount > 0, RestakeError::ZeroAmount);
    require!(
        !ctx.accounts.vault.reward_ops_disabled,
        RestakeError::RewardOpsDisabled
    );
    require!(
        ctx.accounts.reward_mint.mint_authority == COption::Some(ctx.accounts.mint_authority.key()),
        RestakeError::NotMintAuthority
    );

    token::mint_to(
        CpiContext::new(
            ctx.accounts.token_program.key(),
            token::MintTo {
                authority: ctx.accounts.mint_authority.to_account_info(),
                mint: ctx.accounts.reward_mint.to_account_info(),
                to: ctx.accounts.reward_treasury.to_account_info(),
            },
        ),
        amount,
    )?;

    emit!(RewardsAdded {
        vault: ctx.accounts.vault.key(),
        reward_mint: ctx.accounts.reward_mint.key(),
        amount,
    });
    Ok(())
}

/// Vault authority: grant `amount` claimable rewards to a user's position —
/// manual incentives or make-goods outside the emission stream. Gated on
/// `Vault.reward_ops_disabled` (ships disabled for now). Accrues first so
/// the accumulator and liability stay coherent with real elapsed emissions,
/// then books the grant into `pending_rewards`, `total_pending` and
/// `emitted_liability` — claims remain bounded by the treasury and recovery
/// remains bounded by the liability.
pub fn handle_grant_rewards(ctx: Context<GrantRewards>, amount: u64) -> Result<()> {
    require!(amount > 0, RestakeError::ZeroAmount);
    require!(
        !ctx.accounts.vault.reward_ops_disabled,
        RestakeError::RewardOpsDisabled
    );

    let now = slot_from_clock(&ctx.accounts.clock.to_account_info())?;
    accrue(
        &mut ctx.accounts.reward_cfg,
        ctx.accounts.vault.total_shares,
        now,
    )?;

    let amount = amount as u128;
    ctx.accounts.position.pending_rewards = ctx
        .accounts
        .position
        .pending_rewards
        .checked_add(amount)
        .ok_or(RestakeError::Overflow)?;
    let cfg = &mut ctx.accounts.reward_cfg;
    cfg.total_pending = cfg
        .total_pending
        .checked_add(amount)
        .ok_or(RestakeError::Overflow)?;
    cfg.emitted_liability = cfg
        .emitted_liability
        .checked_add(amount)
        .ok_or(RestakeError::Overflow)?;

    emit!(RewardsGranted {
        vault: ctx.accounts.vault.key(),
        user: ctx.accounts.user.key(),
        reward_mint: ctx.accounts.reward_mint.key(),
        amount: amount as u64,
    });
    Ok(())
}

#[event]
pub struct RewardsClaimed {
    pub user: Pubkey,
    pub vault: Pubkey,
    pub reward_mint: Pubkey,
    pub amount: u64,
}

#[event]
pub struct RewardsRecovered {
    pub vault: Pubkey,
    pub reward_mint: Pubkey,
    pub amount: u64,
}

#[event]
pub struct RewardsAdded {
    pub vault: Pubkey,
    pub reward_mint: Pubkey,
    pub amount: u64,
}

#[event]
pub struct RewardsGranted {
    pub vault: Pubkey,
    pub user: Pubkey,
    pub reward_mint: Pubkey,
    pub amount: u64,
}

#[derive(Accounts)]
pub struct InitializeReward<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,

    #[account(mut, has_one = authority, has_one = sol_mint)]
    pub vault: Account<'info, Vault>,

    /// The vault's wSOL mint (`has_one`). The reward mint must differ from it.
    pub sol_mint: Account<'info, Mint>,
    pub reward_mint: Account<'info, Mint>,

    #[account(
        init,
        payer = authority,
        space = 8 + RewardVault::INIT_SPACE,
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,

    #[account(
        init,
        payer = authority,
        token::mint = reward_mint,
        token::authority = vault,
        seeds = [b"reward_treasury", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump,
    )]
    pub reward_treasury: Account<'info, TokenAccount>,

    /// CHECK: canonical clock sysvar; validated again in slot_from_clock.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetEmissions<'info> {
    pub authority: Signer<'info>,

    #[account(has_one = authority)]
    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,
    pub reward_mint: Account<'info, Mint>,

    /// CHECK: canonical clock sysvar; validated again in slot_from_clock.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct FundRewards<'info> {
    #[account(mut)]
    pub funder: Signer<'info>,

    pub vault: Account<'info, Vault>,

    #[account(
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,
    pub reward_mint: Account<'info, Mint>,
    #[account(mut, address = reward_cfg.reward_treasury, token::mint = reward_mint)]
    pub reward_treasury: Account<'info, TokenAccount>,
    #[account(mut, token::mint = reward_mint, token::authority = funder)]
    pub funder_reward_ata: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct ClaimRewards<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    pub vault: Account<'info, Vault>,

    #[account(
        mut,
        seeds = [b"position", vault.key().as_ref(), user.key().as_ref()],
        bump = position.bump,
    )]
    pub position: Account<'info, Position>,

    pub reward_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,

    #[account(mut, address = reward_cfg.reward_treasury, token::mint = reward_mint)]
    pub reward_treasury: Account<'info, TokenAccount>,
    #[account(mut, token::mint = reward_mint, token::authority = user)]
    pub user_reward_ata: Account<'info, TokenAccount>,

    /// CHECK: slot is parsed from the first 8 bytes of the clock's data.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct RecoverRewards<'info> {
    pub authority: Signer<'info>,

    #[account(has_one = authority)]
    pub vault: Account<'info, Vault>,

    pub reward_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,

    #[account(mut, address = reward_cfg.reward_treasury, token::mint = reward_mint)]
    pub reward_treasury: Account<'info, TokenAccount>,
    #[account(mut, token::mint = reward_mint, token::authority = authority)]
    pub admin_reward_ata: Account<'info, TokenAccount>,

    /// CHECK: canonical clock sysvar; validated again in slot_from_clock.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct AddRewards<'info> {
    /// The reward mint's mint authority (checked against the mint on-chain).
    pub mint_authority: Signer<'info>,

    pub vault: Account<'info, Vault>,

    /// mint_to increments `supply`, so the mint must be CPI-writable.
    #[account(mut)]
    pub reward_mint: Account<'info, Mint>,

    #[account(
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,

    #[account(mut, address = reward_cfg.reward_treasury, token::mint = reward_mint)]
    pub reward_treasury: Account<'info, TokenAccount>,

    pub token_program: Program<'info, Token>,
}

#[derive(Accounts)]
pub struct GrantRewards<'info> {
    pub authority: Signer<'info>,

    #[account(mut, has_one = authority)]
    pub vault: Account<'info, Vault>,

    /// Owner of the granted position; only its pubkey is used (PDA seed).
    /// CHECK: bound to `position` by the seeds constraint below.
    pub user: UncheckedAccount<'info>,

    pub reward_mint: Account<'info, Mint>,

    #[account(
        mut,
        seeds = [b"reward", vault.key().as_ref(), reward_mint.key().as_ref()],
        bump = reward_cfg.bump,
    )]
    pub reward_cfg: Account<'info, RewardVault>,

    #[account(
        mut,
        seeds = [b"position", vault.key().as_ref(), user.key().as_ref()],
        bump = position.bump,
    )]
    pub position: Account<'info, Position>,

    /// CHECK: canonical clock sysvar; validated again in slot_from_clock.
    #[account(address = CLOCK_SYSVAR_ID)]
    pub clock: UncheckedAccount<'info>,
}
