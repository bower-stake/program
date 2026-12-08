//! Hand-built CPIs into Kamino's KLend program.
//!
//! The instructions are constructed from raw Anchor discriminators
//! (sha256("global:<ix_name>")[..8]) instead of depending on the kamino-lending
//! crate, so the vault compiles against a single anchor-lang/anchor-spl version
//! and works against both real KLend and the local mock (which mirrors the same
//! discriminator + account layout).
//!
//! Account layouts below were verified against the LIVE mainnet IDL shipped in
//! @kamino-finance/klend-sdk@5.1.11 (dist/idl.json, fetched 2026-10-08):
//!
//! deposit_reserve_liquidity(liquidity_amount: u64):
//!   0  owner                      ro, SIGNER   (the vault PDA)
//!   1  reserve                    mut
//!   2  lending_market             ro
//!   3  lending_market_authority   ro
//!   4  reserve_liquidity_mint     mut
//!   5  reserve_liquidity_supply   mut
//!   6  reserve_collateral_mint    mut
//!   7  user_source_liquidity      mut          (vault wSOL account)
//!   8  user_destination_collateral mut        (vault kToken account)
//!   9  collateral_token_program   ro
//!  10  liquidity_token_program    ro
//!  11  instruction_sysvar_account ro
//!
//! redeem_reserve_collateral(collateral_amount: u64):
//!   0  owner                      ro, SIGNER   (the vault PDA)
//!   1  lending_market             ro
//!   2  reserve                    mut
//!   3  lending_market_authority   ro
//!   4  reserve_liquidity_mint     mut
//!   5  reserve_collateral_mint    mut
//!   6  reserve_liquidity_supply   mut
//!   7  user_source_collateral     mut          (vault kToken account)
//!   8  user_destination_liquidity mut          (vault wSOL account)
//!   9  collateral_token_program   ro
//!  10  liquidity_token_program    ro
//!  11  instruction_sysvar_account ro
//!
//! Note: the deposit and redeem orders DIFFER (reserve / market swap places)
//! and there is no fee_receiver or clock anymore. Re-verify against a fresh
//! klend-sdk release before mainnet deploys.
//!
//! Production clients should also prepend `refresh_reserve` (permissionless;
//! accounts: reserve mut, lending_market, pyth_oracle, switchboard_price,
//! switchboard_twap, scope_prices) in the same transaction.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke_signed;
use sha2::{Digest, Sha256};

pub fn cpi_deposit_reserve_liquidity<'info>(
    kamino_program: &AccountInfo<'info>,
    // signer + accounts, in the verified IDL order:
    owner: &AccountInfo<'info>, // vault PDA
    reserve: &AccountInfo<'info>,
    lending_market: &AccountInfo<'info>,
    lending_market_authority: &AccountInfo<'info>,
    reserve_liquidity_mint: &AccountInfo<'info>,
    reserve_liquidity_supply: &AccountInfo<'info>,
    reserve_collateral_mint: &AccountInfo<'info>,
    user_source_liquidity: &AccountInfo<'info>,
    user_destination_collateral: &AccountInfo<'info>,
    token_program: &AccountInfo<'info>, // used for both token-program slots
    instruction_sysvar: &AccountInfo<'info>,
    liquidity_amount: u64,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = vec![
        AccountMeta::new_readonly(owner.key(), true),
        AccountMeta::new(reserve.key(), false),
        AccountMeta::new_readonly(lending_market.key(), false),
        AccountMeta::new_readonly(lending_market_authority.key(), false),
        AccountMeta::new(reserve_liquidity_mint.key(), false),
        AccountMeta::new(reserve_liquidity_supply.key(), false),
        AccountMeta::new(reserve_collateral_mint.key(), false),
        AccountMeta::new(user_source_liquidity.key(), false),
        AccountMeta::new(user_destination_collateral.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(instruction_sysvar.key(), false),
    ];
    let mut data = sighash("deposit_reserve_liquidity").to_vec();
    data.extend_from_slice(&liquidity_amount.to_le_bytes());

    let infos = [
        kamino_program.clone(),
        owner.clone(),
        reserve.clone(),
        lending_market.clone(),
        lending_market_authority.clone(),
        reserve_liquidity_mint.clone(),
        reserve_liquidity_supply.clone(),
        reserve_collateral_mint.clone(),
        user_source_liquidity.clone(),
        user_destination_collateral.clone(),
        token_program.clone(),
        token_program.clone(),
        instruction_sysvar.clone(),
    ];
    invoke_signed(
        &Instruction {
            program_id: kamino_program.key(),
            accounts,
            data,
        },
        &infos,
        signer_seeds,
    )?;
    Ok(())
}

pub fn cpi_redeem_reserve_collateral<'info>(
    kamino_program: &AccountInfo<'info>,
    owner: &AccountInfo<'info>, // vault PDA
    lending_market: &AccountInfo<'info>,
    reserve: &AccountInfo<'info>,
    lending_market_authority: &AccountInfo<'info>,
    reserve_liquidity_mint: &AccountInfo<'info>,
    reserve_collateral_mint: &AccountInfo<'info>,
    reserve_liquidity_supply: &AccountInfo<'info>,
    user_source_collateral: &AccountInfo<'info>,
    user_destination_liquidity: &AccountInfo<'info>,
    token_program: &AccountInfo<'info>,
    instruction_sysvar: &AccountInfo<'info>,
    collateral_amount: u64,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = vec![
        AccountMeta::new_readonly(owner.key(), true),
        AccountMeta::new_readonly(lending_market.key(), false),
        AccountMeta::new(reserve.key(), false),
        AccountMeta::new_readonly(lending_market_authority.key(), false),
        AccountMeta::new(reserve_liquidity_mint.key(), false),
        AccountMeta::new(reserve_collateral_mint.key(), false),
        AccountMeta::new(reserve_liquidity_supply.key(), false),
        AccountMeta::new(user_source_collateral.key(), false),
        AccountMeta::new(user_destination_liquidity.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(instruction_sysvar.key(), false),
    ];
    let mut data = sighash("redeem_reserve_collateral").to_vec();
    data.extend_from_slice(&collateral_amount.to_le_bytes());

    let infos = [
        kamino_program.clone(),
        owner.clone(),
        lending_market.clone(),
        reserve.clone(),
        lending_market_authority.clone(),
        reserve_liquidity_mint.clone(),
        reserve_collateral_mint.clone(),
        reserve_liquidity_supply.clone(),
        user_source_collateral.clone(),
        user_destination_liquidity.clone(),
        token_program.clone(),
        token_program.clone(),
        instruction_sysvar.clone(),
    ];
    invoke_signed(
        &Instruction {
            program_id: kamino_program.key(),
            accounts,
            data,
        },
        &infos,
        signer_seeds,
    )?;
    Ok(())
}

/// Anchor-style instruction discriminator: first 8 bytes of
/// sha256("global:<ix_name>").
fn sighash(ix_name: &str) -> [u8; 8] {
    let mut hasher = Sha256::new();
    hasher.update(b"global:");
    hasher.update(ix_name.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    digest[..8].try_into().expect("slice is exactly 8 bytes")
}
