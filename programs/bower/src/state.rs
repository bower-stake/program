use anchor_lang::prelude::*;

/// Hard cap on the withdrawal fee the admin can configure (10%).
pub const MAX_FEE_BPS: u16 = 1_000;

/// Slots that must pass after a deposit before the position can be withdrawn.
///
/// This is the Kamino Farms cooldown (`lastStakeTs + lockingDuration`),
/// measured in slots because that is the clock this program already uses.
/// The whole position stays locked until this many slots have passed,
/// including shares from earlier deposits. A Jito bundle runs in a single
/// slot — the clock does not advance between its transactions — so a
/// withdraw in that bundle still sees the deposit slot and reverts. The
/// bundle is dropped. The wait is fixed and short, so an exit cannot be
/// stuck forever.
pub const WITHDRAW_DELAY_SLOTS: u64 = 5;

/// Hard cap on reward emissions: 1e12 raw units per slot (1e6 tokens/slot at
/// 6 decimals). A century of accrual at this cap still fits in the u128
/// index. Accrual is also checked, and a chunk that would overflow stops the
/// stream instead of panicking the withdrawal.
pub const MAX_EMISSIONS_PER_SLOT: u64 = 1_000_000_000_000;

/// Canonical LastRestartSlot sysvar, read as an ACCOUNT (no syscall path):
/// its 8-byte data IS the bincode-serialized `{ last_restart_slot: u64 }`.
pub const LAST_RESTART_SLOT_SYSVAR_ID: Pubkey =
    pubkey!("SysvarLastRestartS1ot1111111111111111111111");

/// Canonical clock sysvar address. Reward timing reads the slot from this
/// account only — it is validated everywhere it is consumed (audit H-1).
pub const CLOCK_SYSVAR_ID: Pubkey = pubkey!("SysvarC1ock11111111111111111111111111111111");

/// Canonical instructions sysvar, required by the current KLend CPI layout.
pub const INSTRUCTIONS_SYSVAR_ID: Pubkey = pubkey!("Sysvar1nstructions1111111111111111111111111");

/// The only key allowed to call `initialize`. The vault PDA seeds
/// ([b"vault", reserve]) are deterministic, so a permissionless `initialize`
/// is raceable: whoever lands it first seizes authority of the
/// canonical vault for that reserve. Gating initialization on the deployer
/// key closes that (the initializer becomes the vault authority).
pub const ALLOWED_INITIALIZER: Pubkey = pubkey!("FhyoGAk3mRpXCNbhP2CBWPq5eo7K18Smj8SYMqau9zRB");

/// Mainnet KLend (verified against @kamino-finance/klend-sdk@5.1.11).
/// `initialize` enforces this exact program id (audit I-2, closed
/// 2026-10-18) — the vault can never be pointed at a mock or lookalike.
pub const KLEND_MAINNET_PROGRAM: Pubkey = pubkey!("KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD");

/// Global vault state, one per (vault seed, kamino reserve) pair.
///
/// The vault is the sole custodian: user wSOL flows through the vault's wSOL
/// account into a Kamino reserve, and the resulting kTokens (reserve collateral)
/// stay in the vault's kToken account. There is no receipt token — each user
/// holds a single `Position` PDA whose `shares` (minted-collateral units) are
/// the claim on the pool, so rsSOL-style extra tokens don't exist.
#[account]
#[derive(InitSpace)]
pub struct Vault {
    /// Admin: can pause, set the withdrawal fee and fee treasury.
    pub authority: Pubkey,
    /// wSOL mint this vault accepts for deposits.
    pub sol_mint: Pubkey,
    /// Kamino KLend program the CPIs target (or a mock in tests).
    pub kamino_program: Pubkey,
    /// KLend market the reserve belongs to.
    pub kamino_market: Pubkey,
    /// KLend reserve the vault restakes into.
    pub kamino_reserve: Pubkey,
    /// Vault-owned wSOL token account (pre-restake buffer / redemption sink).
    pub vault_sol: Pubkey,
    /// Vault-owned kToken account holding the restaked collateral.
    pub vault_ctoken: Pubkey,
    /// wSOL token account receiving withdrawal fees.
    pub treasury: Pubkey,
    /// Reward mint of the vault's single emission stream
    /// (`Pubkey::default()` = no stream). Set once by `initialize_reward`;
    /// its presence is what makes the deposit/withdraw reward checkpoint
    /// mandatory — without an on-chain flag the checkpoint would be a
    /// client-optional account and a late depositor could omit it to farm
    /// emissions accrued before their shares existed (fixed 2026-10-18).
    pub reward_mint: Pubkey,
    /// Sum of all position shares; the reward emission denominator.
    pub total_shares: u64,
    /// Withdrawal fee in basis points, capped at MAX_FEE_BPS.
    pub withdraw_fee_bps: u16,
    /// Fees assessed on withdrawals and not yet moved to `treasury`.
    /// They sit in `vault_sol` until `collect_fees`, so a frozen or
    /// self-referential treasury cannot revert the user's exit.
    pub pending_fees: u64,
    /// TEMPORARILY CLOSED, waiting for an audit. Kill switch for fresh
    /// stakes: while paused, only deposits into positions that ALREADY hold
    /// shares are accepted — a deposit into a share-less position (new
    /// `init_if_needed` account, a drained or empty shell) reverts with
    /// `Paused`. Withdrawals are NEVER pausable — funds must always be
    /// exitable (audit M-1). Flipped by the vault authority in `pause`.
    pub paused: bool,
    /// Two-step authority handover: set by the current authority, must be
    /// accepted by the new key before it takes effect.
    pub pending_authority: Pubkey,
    /// Kill switch for the direct reward operations (`add_rewards`,
    /// `grant_rewards`). Initialized `true` — the feature ships DISABLED
    /// for now; the authority can open it later via
    /// `set_reward_ops_disabled(false)`. Only those two instructions are
    /// gated: emissions, `fund_rewards`, claims and recovery are unaffected.
    pub reward_ops_disabled: bool,
    /// Vault PDA bump.
    pub bump: u8,
}

impl Vault {
    pub fn credit_deposit(&mut self, minted: u64) -> Result<()> {
        self.total_shares = self
            .total_shares
            .checked_add(minted)
            .ok_or(crate::RestakeError::Overflow)?;
        Ok(())
    }

    pub fn record_withdrawal(&mut self, shares: u64, fee: u64) -> Result<()> {
        self.total_shares = self
            .total_shares
            .checked_sub(shares)
            .ok_or(crate::RestakeError::Overflow)?;
        self.pending_fees = self
            .pending_fees
            .checked_add(fee)
            .ok_or(crate::RestakeError::Overflow)?;
        Ok(())
    }
}

/// Fixed-point scale for the per-share reward accumulator (1e18).
pub const REWARD_SCALE: u128 = 1_000_000_000_000_000_000;

/// Emissions config for the vault's single reward token, Synthetix-style.
///
/// Global accumulator: on every touch (deposit/withdraw/claim),
/// `per_share_stored += dt * emissions_per_slot * REWARD_SCALE / total_shares`,
/// capped at `emissions_until_slot`. The admin must pre-fund the treasury for
/// the whole emission window; an underfunded stream pays what it can.
#[account]
#[derive(InitSpace)]
pub struct RewardVault {
    /// Parent vault PDA.
    pub vault: Pubkey,
    /// Reward token distributed to position holders.
    pub reward_mint: Pubkey,
    /// Token account holding undistributed rewards (authority = vault PDA).
    pub reward_treasury: Pubkey,
    /// Raw tokens emitted per slot while active.
    pub emissions_per_slot: u64,
    /// Slot at which emissions stop.
    pub emissions_until_slot: u64,
    /// Last slot the accumulator was updated.
    pub last_update_slot: u64,
    /// Global per-share reward accumulator, in REWARD_SCALE units.
    pub per_share_stored: u128,
    /// Checkpointed-but-unclaimed rewards summed over all positions.
    /// Subset of `emitted_liability` (a position that has not been touched
    /// yet is owed but not yet in this sum).
    pub total_pending: u128,
    /// Raw tokens emitted while shares were outstanding. An upper bound on
    /// what checkpoints can pay, including a single checkpoint that spans
    /// several intervals (that floor can exceed the sum of the per-interval
    /// floors). Decreased on claim and on a proven forgiveness.
    /// `recover_rewards` may only take the treasury balance above this, and
    /// only after accruing to the end of the window. A few raw units can
    /// remain here forever when no checkpoint can reach them.
    pub emitted_liability: u128,
    /// Config PDA bump.
    pub bump: u8,
}

/// The one account per original (vault, user) identity: stake and reward state.
/// PDA seeds: [b"position", vault, original owner].
#[account]
#[derive(InitSpace)]
pub struct Position {
    /// Current position authority.
    pub owner: Pubkey,
    /// Share units backing this position (= kTokens minted at deposit time,
    /// accumulated across deposits). Claim = shares / vault.total_shares.
    pub shares: u64,
    /// Accumulator value at the user's last reward checkpoint.
    pub reward_per_share_paid: u128,
    /// Rewards accrued but not yet claimed.
    pub pending_rewards: u128,
    /// Slot of the latest deposit. `0` until the first one.
    /// The whole position stays locked until `last_deposit_slot +
    /// WITHDRAW_DELAY_SLOTS`, including shares from earlier deposits.
    pub last_deposit_slot: u64,
    pub bump: u8,
}

impl Position {
    /// Fix for the PDA pre-init vuln: a position PDA can be pre-created with
    /// a zeroed owner, stranding whoever really funds it.
    pub fn sync_controller(&mut self, depositor: Pubkey, minted: u64) {
        // The pre-deposit share count is what gets compared.
        if self.shares < minted {
            self.owner = depositor;
        }
    }

    pub fn credit_shares(&mut self, minted: u64) -> Result<()> {
        self.shares = self
            .shares
            .checked_add(minted)
            .ok_or(crate::RestakeError::Overflow)?;
        Ok(())
    }

    pub fn note_deposit(&mut self, now_slot: u64) {
        self.last_deposit_slot = now_slot;
    }

    pub fn debit_shares(&mut self, shares: u64) -> Result<()> {
        self.shares = self
            .shares
            .checked_sub(shares)
            .ok_or(crate::RestakeError::InsufficientShares)?;
        Ok(())
    }

    pub fn controller(&self) -> Pubkey {
        self.owner
    }

    /// `true` once `WITHDRAW_DELAY_SLOTS` have passed since the last deposit.
    /// The deposit slot — one transaction or a whole Jito bundle — is still locked.
    pub fn withdraw_delay_elapsed(&self, now_slot: u64) -> Result<bool> {
        if self.last_deposit_slot == 0 {
            return Ok(true);
        }
        let ready_at = self
            .last_deposit_slot
            .checked_add(WITHDRAW_DELAY_SLOTS)
            .ok_or(crate::RestakeError::Overflow)?;
        Ok(now_slot >= ready_at)
    }
}
