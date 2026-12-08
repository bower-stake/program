use anchor_lang::prelude::*;

#[error_code]
pub enum RestakeError {
    #[msg("Vault is paused")]
    Paused,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Reserve minted zero collateral for the deposit")]
    ZeroMinted,
    #[msg("SOL received is below the requested minimum")]
    SlippageExceeded,
    #[msg("Fee exceeds the maximum allowed (MAX_FEE_BPS)")]
    FeeTooHigh,
    #[msg("Arithmetic overflow")]
    Overflow,
    #[msg("Kamino program must be the canonical mainnet KLend program")]
    KaminoProgramInvalid,
    #[msg("Reserve liquidity mint does not match the vault wSOL mint")]
    WrongReserveMint,
    #[msg("Emissions window must end in the future")]
    EmissionsWindowInvalid,
    #[msg("Reward mint must differ from the share mint")]
    RewardMintNotAllowed,
    #[msg("Reward accounts must come in (config, user_checkpoint) pairs")]
    MalformedRewardAccounts,
    #[msg("Reward config does not belong to this vault/user pair")]
    RewardConfigMismatch,
    #[msg("No rewards accrued to claim")]
    NothingToClaim,
    #[msg("Position does not hold enough shares")]
    InsufficientShares,
    #[msg("Position still holds shares or unclaimed rewards")]
    PositionNotEmpty,
    #[msg("Clock account is not the canonical clock sysvar")]
    ClockSysvarInvalid,
    #[msg("Emissions exceed MAX_EMISSIONS_PER_SLOT")]
    EmissionsCapExceeded,
    #[msg("Signer is not the pending authority")]
    NotPendingAuthority,
    #[msg("Emission window is still active")]
    WindowActive,
    #[msg("A reward stream is live: pass its config account to checkpoint emissions")]
    RewardCheckpointRequired,
    #[msg("Vault has no reward stream; omit the reward config account")]
    NoRewardStream,
    #[msg("Reward config mint does not match the vault's stream")]
    RewardMintMismatch,
    #[msg("Vault already has a reward stream (single-stream design)")]
    RewardStreamExists,
    #[msg("No recoverable reward surplus beyond promised rewards")]
    NothingToRecover,
    #[msg("Kamino reserve/market account is not owned by the KLend program")]
    KaminoAccountInvalid,
    #[msg("Reserve collateral mint must differ from the wSOL mint")]
    CollateralMintInvalid,
    #[msg("Vault token account mint does not match the reserve's mint")]
    CtokenMintMismatch,
    #[msg("Vault kToken balance is below total shares (ledger invariant broken)")]
    LedgerInconsistent,
    #[msg("Fee treasury cannot be the vault's own wSOL account")]
    TreasuryInvalid,
    #[msg("No surplus wSOL or kTokens to sweep")]
    NothingToSweep,
    #[msg("The position is still inside the withdrawal delay after its latest deposit")]
    WithdrawDelayActive,
    #[msg("The add/grant reward operations are disabled on this vault")]
    RewardOpsDisabled,
    #[msg("Signer is not the reward mint's mint authority")]
    NotMintAuthority,
    #[msg("Emissions rate must be greater than zero")]
    EmissionsRateZero,
    #[msg("Only the designated deployer may initialize a vault")]
    UnauthorizedInitializer,
}
