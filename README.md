# Bower — wSOL restaking with layered rewards

**Program ID (Solana mainnet):** `5ZfN6LSr6zp54uBRnjbK83jwyeNrts2AwhfnBobruXyt`

Bower is a restaking protocol for SOL: deposit wrapped SOL once and earn
**two stacked sources of yield** —

1. **Base lending yield** from Kamino Lend (KLend): deposits are restaked
   into the largest SOL reserve on Kamino, and the kToken share price
   appreciates continuously as the reserve accrues lending interest.
2. **Additional rewards** from Bower's own **incentive emissions stream**:
   the vault treasury streams reward tokens to stakers per slot, pro-rata
   by share weight, alongside the base yield.

No receipt token, no rebasing, no claim complexity — one deposit, one
position account, every reward checkpointed exactly where the shares live.

```
user wSOL ──deposit──▶ vault ──KLend restake──▶ reserve (kTokens accrue interest)
                          │
                          └──▶ Position PDA (shares 1:1 with kTokens)
                                   └── earns: rising kToken price  +  emissions stream
```

## How it works

- **Restake once** — a deposit is pulled into the vault's wSOL account and
  restaked into the Kamino SOL reserve in the same transaction. The position
  is credited shares equal to the kTokens minted. Interest accrual is
  automatic (kToken exchange-rate growth): nothing to claim, nothing to
  compound.
- **Emissions on top** — an optional single reward stream per vault pays a
  fixed rate per slot until a chosen horizon, distributed strictly by time
  in the pool. Checkpoints on every deposit, withdraw and claim mean a late
  depositor only earns from the moment they enter — no retroactive farming.
- **Positions** — shares live in a per-user `Position` PDA
  (`["position", vault, owner]`).
- **Safety rails** — deposits and withdrawals carry explicit slippage
  guards; fresh deposits lock a position for `WITHDRAW_DELAY_SLOTS`;
  withdrawals are **never** pausable or blockable by fees; the vault PDA is
  the sole custodian and admin handover is two-step.

## Instructions

| Group | Instructions |
|---|---|
| Vault | `initialize`, `deposit`, `withdraw`, `close_position` |
| Admin | `pause`, `set_withdraw_fee`, `set_treasury`, `collect_fees`, `sweep_surplus`, `propose_authority`, `accept_authority` |
| Rewards | `initialize_reward`, `set_emissions`, `fund_rewards`, `claim_rewards`, `recover_rewards` |

## Layout & commands

```
programs/bower/src/     Anchor program (instructions, state, reward math)
tests/                  integration suite against real KLend on a mainnet fork
scripts/mainnet/        operator scripts, dry-run by default
idl/bower.json          committed IDL — the machine-readable interface
```

```sh
anchor build          # build program + IDL
cargo test -p bower   # unit tests
yarn test             # full suite: real Kamino on a forked environment
```
