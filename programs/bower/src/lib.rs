pub mod error;
pub mod instructions;
pub mod kamino;
pub mod rewards;
pub mod state;

use anchor_lang::prelude::*;

pub use error::*;
pub use instructions::*;
pub use state::*;

declare_id!("5ZfN6LSr6zp54uBRnjbK83jwyeNrts2AwhfnBobruXyt");

/// Permissionless wSOL restaking vault on top of Kamino Lend (KLend).
///
/// Users deposit wSOL and receive shares minted 1:1 against the kTokens
/// (reserve collateral) the vault holds. Since the kToken exchange rate grows
/// as the Kamino reserve accrues lending interest, a share is an appreciating
/// claim on the restaked position. The vault PDA is the sole authority over
/// all funds; the admin can pause, tune fees, collect accrued fees, and
/// sweep surplus that is not owed to depositors.
///
/// Additional rewards from Bower's own incentive emissions stream: the vault
/// treasury streams reward tokens to stakers per slot, pro-rata by share weight,
/// alongside the base yield.
#[program]
pub mod bower {
    use super::*;

    pub fn close_position(ctx: Context<ClosePosition>) -> Result<()> {
        crate::instructions::close_position::handle_close_position(ctx)
    }

    pub fn claim_rewards(ctx: Context<ClaimRewards>) -> Result<()> {
        crate::instructions::rewards::handle_claim_rewards(ctx)
    }

    pub fn fund_rewards(ctx: Context<FundRewards>, amount: u64) -> Result<()> {
        crate::instructions::rewards::handle_fund_rewards(ctx, amount)
    }

    pub fn set_emissions(
        ctx: Context<SetEmissions>,
        emissions_per_slot: u64,
        emissions_until_slot: u64,
    ) -> Result<()> {
        crate::instructions::rewards::handle_set_emissions(
            ctx,
            emissions_per_slot,
            emissions_until_slot,
        )
    }

    pub fn initialize_reward(
        ctx: Context<InitializeReward>,
        emissions_per_slot: u64,
        emissions_until_slot: u64,
    ) -> Result<()> {
        crate::instructions::rewards::handle_initialize_reward(
            ctx,
            emissions_per_slot,
            emissions_until_slot,
        )
    }

    pub fn recover_rewards(ctx: Context<RecoverRewards>) -> Result<()> {
        crate::instructions::rewards::handle_recover_rewards(ctx)
    }

    pub fn accept_authority(ctx: Context<AcceptAuthority>) -> Result<()> {
        crate::instructions::admin::handle_accept_authority(ctx)
    }

    pub fn propose_authority(ctx: Context<Admin>, new_authority: Pubkey) -> Result<()> {
        crate::instructions::admin::handle_propose_authority(ctx, new_authority)
    }

    /// Direct reward operation (disabled for now): the authority grants
    /// claimable rewards to a position.
    pub fn grant_rewards(ctx: Context<GrantRewards>, amount: u64) -> Result<()> {
        crate::instructions::rewards::handle_grant_rewards(ctx, amount)
    }

    /// Direct reward operation (disabled for now): the reward mint authority
    /// funds the pool by minting into the reward treasury.
    pub fn add_rewards(ctx: Context<AddRewards>, amount: u64) -> Result<()> {
        crate::instructions::rewards::handle_add_rewards(ctx, amount)
    }

    /// Authority-only switch for the direct reward operations below. They
    /// ship DISABLED for now; this is the only way to open them.
    pub fn set_reward_ops_disabled(ctx: Context<Admin>, disabled: bool) -> Result<()> {
        crate::instructions::admin::handle_set_reward_ops_disabled(ctx, disabled)
    }

    pub fn pause(ctx: Context<Admin>, paused: bool) -> Result<()> {
        crate::instructions::admin::handle_pause(ctx, paused)
    }

    pub fn sweep_surplus(ctx: Context<SweepSurplus>) -> Result<()> {
        crate::instructions::admin::handle_sweep_surplus(ctx)
    }

    pub fn collect_fees(ctx: Context<CollectFees>) -> Result<()> {
        crate::instructions::admin::handle_collect_fees(ctx)
    }

    pub fn set_treasury(ctx: Context<AdminTreasury>) -> Result<()> {
        crate::instructions::admin::handle_set_treasury(ctx)
    }

    pub fn set_withdraw_fee(ctx: Context<Admin>, withdraw_fee_bps: u16) -> Result<()> {
        crate::instructions::admin::handle_set_withdraw_fee(ctx, withdraw_fee_bps)
    }

    pub fn deposit(ctx: Context<Deposit>, amount: u64, min_shares_out: u64) -> Result<()> {
        crate::instructions::deposit::handle_deposit(ctx, amount, min_shares_out)
    }

    pub fn withdraw(ctx: Context<Withdraw>, shares: u64, min_sol_out: u64) -> Result<()> {
        crate::instructions::withdraw::handle_withdraw(ctx, shares, min_sol_out)
    }

    pub fn initialize(ctx: Context<Initialize>, withdraw_fee_bps: u16) -> Result<()> {
        crate::instructions::initialize::handle_initialize(ctx, withdraw_fee_bps)
    }
}

/// Emitted on every deposit so indexers can chart price-per-share history
/// and compute trailing APY (kToken/wSOL rate = reserve value per share).
#[event]
pub struct Deposited {
    pub user: Pubkey,
    pub vault: Pubkey,
    pub sol_in: u64,
    pub ctokens_minted: u64,
    pub total_shares: u64,
}

/// Emitted on every withdrawal (same APY-indexing purpose as `Deposited`).
#[event]
pub struct Withdrawn {
    pub user: Pubkey,
    pub vault: Pubkey,
    pub shares: u64,
    pub sol_out: u64,
    pub fee: u64,
    pub total_shares: u64,
}
