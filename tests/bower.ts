/**
 * Bower — end-to-end suite against the REAL Kamino KLend program.
 *
 * Runs on a surfpool mainnet fork via scripts/simnet.sh:
 *   1. surfpool clones the mainnet fixture (reserve, market, KLend, wSOL),
 *   2. the vault is deployed with `surfnet_writeProgram`,
 *   3. testers get SOL from the fork's genesis airdrop and wSOL by writing
 *      funded token accounts into fork state (`surfnet_setAccount`).
 *
 * The fork's reserve rate is mainnet's real, off-par rate and only accrues
 * when KLend refreshes, so share-price math is asserted against that fixed
 * rate; reward timing is asserted against actual fork slots (one per tx).
 */

import * as anchor from "@coral-xyz/anchor";
import { BN, Program } from "@coral-xyz/anchor";
import { expect } from "chai";
import fs from "fs";
import os from "os";
import {
  TOKEN_PROGRAM_ID,
  ASSOCIATED_TOKEN_PROGRAM_ID,
  createAssociatedTokenAccountInstruction,
  createAccount,
  closeAccount,
  createMint,
  mintTo,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import type { Bower } from "../target/types/bower";
import {
  WSOL_MINT,
  KLEND_PROGRAM,
  LENDING_MARKET,
  RESERVE_COLLATERAL_MINT,
  SECONDS_PER_YEAR,
  SOL_RESERVE,
  User,
  VaultUnderTest,
  annualizeApy,
  clockSlot,
  expectRevert,
  timeTravelToSlot,
  WITHDRAW_DELAY_SLOTS,
  loadPayerKeypair,
  makeProvider,
  pda,
  sendTx,
  tokenBalance,
  sol,
} from "./helpers";

const EMISSIONS_PER_SLOT = 1_000; // reward tokens emitted per block
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
/** Reward-token units: the test reward mint has 6 decimals. */
const reward = (whole: number): BN => new BN(whole).mul(new BN(1_000_000));

describe("Bower: a wSOL restaking vault on real Kamino KLend", () => {
  // ---- actors -----------------------------------------------------------
  const payerKp = loadPayerKeypair();
  const provider = makeProvider(payerKp);
  anchor.setProvider(provider);
  const program = anchor.workspace.Bower as Program<Bower>;

  const alice = new User(provider, payerKp, payerKp); // vault admin + main tester
  const bob = new User(provider, payerKp, anchor.web3.Keypair.generate());

  // ---- fixture ----------------------------------------------------------
  const solMint = new anchor.web3.PublicKey(WSOL_MINT);
  const vault = new VaultUnderTest(program, provider, payerKp, SOL_RESERVE);

  let rewardMint: anchor.web3.PublicKey;
  let rewardCfg: anchor.web3.PublicKey;
  let rewardTreasury: anchor.web3.PublicKey;

  let treasuryAta: anchor.web3.PublicKey;

  before("fork: fund the actors with mocked wSOL and a reward token", async () => {
    // SOL: surfpool airdrops the payer at genesis; bob gets a transfer.
    await bob.fundSol();

    // Dedicated fee treasury: the treasury account can't be the same as the
    // depositor's wSOL account (duplicate-mutable-account constraint).
    const treasuryOwner = anchor.web3.Keypair.generate();
    treasuryAta = getAssociatedTokenAddressSync(solMint, treasuryOwner.publicKey);
    await provider.sendAndConfirm(
      new anchor.web3.Transaction().add(
        createAssociatedTokenAccountInstruction(
          alice.publicKey,
          treasuryAta,
          treasuryOwner.publicKey,
          solMint,
          TOKEN_PROGRAM_ID,
          ASSOCIATED_TOKEN_PROGRAM_ID
        )
      )
    );

    // wSOL: write funded token accounts into fork state (mocked, so no
    // wrapping needed). Raw lamports (9 decimals): 1e15 = 1M wSOL — kept
    // under 2^53 so the JS number stays exact.
    await alice.mockSolBalance(1_000_000 * 1_000_000_000);
    await bob.mockSolBalance(1_000_000 * 1_000_000_000);

    // Reward token: a fresh mint the payer controls, funded like any
    // incentive program would fund it.
    rewardMint = await createMint(provider.connection, payerKp, alice.publicKey, null, 6);
    await alice.ensureAta(rewardMint);
    await bob.ensureAta(rewardMint);
    await mintTo(provider.connection, payerKp, rewardMint, alice.rewardAta(rewardMint), payerKp, 50_000 * 1e6);
  });

  // ---- deployment -------------------------------------------------------

  it("the fork has the SOL reserve, the market, KLend, and the vault program", async () => {
    for (const key of [SOL_RESERVE, LENDING_MARKET, KLEND_PROGRAM]) {
      expect(await provider.connection.getAccountInfo(new anchor.web3.PublicKey(key))).to.not.be.null;
    }
    const deployed = await provider.connection.getAccountInfo(program.programId);
    expect(deployed?.executable).to.be.true;
  });

  it("the deployer initializes the vault against the SOL reserve", async () => {
    await vault.initialize(alice, { treasury: treasuryAta });

    const v = await program.account.vault.fetch(vault.vault);
    expect(v.authority.equals(alice.publicKey)).to.be.true;
    expect(Number(v.totalShares)).to.equal(0);
  });

  // ---- initialization hardening (2026-10-18 defense-in-depth) ----------

  it("initialize rejects a non-canonical KLend program", async () => {
    const reserve = anchor.web3.Keypair.generate().publicKey;
    const vaultKey = pda([Buffer.from("vault"), reserve.toBuffer()], program.programId);
    const ix = await program.methods
      .initialize(0)
      .accounts({
        payer: alice.publicKey,
        vault: vaultKey,
        solMint,
        reserveLiquidityMint: solMint,
        vaultSol: pda([Buffer.from("sol"), vaultKey.toBuffer()], program.programId),
        vaultCtoken: pda([Buffer.from("ctoken"), vaultKey.toBuffer()], program.programId),
        treasury: treasuryAta,
        kaminoProgram: program.programId, // executable, but NOT KLend
        kaminoReserve: reserve,
        kaminoMarket: new anchor.web3.PublicKey(LENDING_MARKET),
        reserveCollateralMint: new anchor.web3.PublicKey(RESERVE_COLLATERAL_MINT),
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: anchor.web3.SystemProgram.programId,
      })
      .instruction();
    await expectRevert(
      sendTx(provider, new anchor.web3.Transaction().add(ix), [], "init-fake-program"),
      "KaminoProgramInvalid"
    );
  });

  it("initialize rejects a reserve account not owned by KLend", async () => {
    const reserve = anchor.web3.Keypair.generate().publicKey;
    const vaultKey = pda([Buffer.from("vault"), reserve.toBuffer()], program.programId);
    const ix = await program.methods
      .initialize(0)
      .accounts({
        payer: alice.publicKey,
        vault: vaultKey,
        solMint,
        reserveLiquidityMint: solMint,
        vaultSol: pda([Buffer.from("sol"), vaultKey.toBuffer()], program.programId),
        vaultCtoken: pda([Buffer.from("ctoken"), vaultKey.toBuffer()], program.programId),
        treasury: treasuryAta,
        kaminoProgram: new anchor.web3.PublicKey(KLEND_PROGRAM),
        kaminoReserve: reserve, // never owned by KLend
        kaminoMarket: new anchor.web3.PublicKey(LENDING_MARKET),
        reserveCollateralMint: new anchor.web3.PublicKey(RESERVE_COLLATERAL_MINT),
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: anchor.web3.SystemProgram.programId,
      })
      .instruction();
    await expectRevert(
      sendTx(provider, new anchor.web3.Transaction().add(ix), [], "init-fake-reserve"),
      "KaminoAccountInvalid"
    );
  });

  it("initialize rejects a self-referential collateral mint", async () => {
    const reserve = anchor.web3.Keypair.generate().publicKey;
    const vaultKey = pda([Buffer.from("vault"), reserve.toBuffer()], program.programId);
    const ix = await program.methods
      .initialize(0)
      .accounts({
        payer: alice.publicKey,
        vault: vaultKey,
        solMint,
        reserveLiquidityMint: solMint,
        vaultSol: pda([Buffer.from("sol"), vaultKey.toBuffer()], program.programId),
        vaultCtoken: pda([Buffer.from("ctoken"), vaultKey.toBuffer()], program.programId),
        treasury: treasuryAta,
        kaminoProgram: new anchor.web3.PublicKey(KLEND_PROGRAM),
        kaminoReserve: reserve,
        kaminoMarket: new anchor.web3.PublicKey(LENDING_MARKET),
        reserveCollateralMint: solMint, // same as the deposited mint
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: anchor.web3.SystemProgram.programId,
      })
      .instruction();
    await expectRevert(
      sendTx(provider, new anchor.web3.Transaction().add(ix), [], "init-self-mint"),
      "CollateralMintInvalid"
    );
  });

  // ---- deposits & withdrawals ------------------------------------------

  it("a deposit credits the position 1:1 with the kTokens KLend minted", async () => {
    await vault.deposit(alice, sol(250));

    const shares = await vault.sharesOf(alice);
    const kTokens = await vault.kTokens();
    expect(shares.toString()).to.equal(kTokens.toString());
    expect((await vault.totalShares()).toString()).to.equal(kTokens.toString());
  });

  it("deposit rejects a mismatched reserve collateral mint", async () => {
    // The vault's kToken account is mint-bound to the configured collateral
    // mint; passing any other mint in the CPI slot must fail fast.
    await expectRevert(
      vault.deposit(alice, sol(1), { overrides: { reserveCollateralMint: solMint } }),
      "CtokenMintMismatch"
    );
  });

  it("deposit rejects a forged KLend market authority", async () => {
    // Must be the genuine KLend PDA (["lma", market], klend), not a
    // lookalike account that would sail into the CPI unchecked.
    await expectRevert(
      vault.deposit(alice, sol(1), { overrides: { lendingMarketAuthority: alice.publicKey } }),
      "KaminoAccountInvalid"
    );
  });

  it("a second deposit, blocks later, accumulates and keeps the ledger invariant", async () => {
    // The reserve's kTokens are off-par (~1.316 wSOL each), so shares rise by
    // the kTokens minted, not by the wSOL amount — assert the invariant.
    const sharesBefore = await vault.sharesOf(alice);
    const ktBefore = await vault.kTokens();
    await vault.deposit(alice, sol(250));

    const sharesAfter = await vault.sharesOf(alice);
    expect(sharesAfter.sub(sharesBefore).toString())
      .to.equal((BigInt(await vault.kTokens()) - ktBefore).toString());
    expect((await vault.totalShares()).toString()).to.equal((await vault.kTokens()).toString());
  });

  it("a deposit with an impossible min-shares requirement reverts", async () => {
    await expectRevert(
      vault.deposit(alice, sol(10_000), { minSharesOut: new BN("18446744073709551615") }),
      "SlippageExceeded"
    );
  });

  it("withdrawing more shares than held reverts", async () => {
    await expectRevert(vault.withdraw(alice, sol(2_500)), "InsufficientShares");
  });

  it("a deposit cannot be withdrawn in the same slot, even as a second transaction", async () => {
    // A Jito bundle is several transactions that share one slot. The clock
    // does not move between them, so a withdraw after a deposit in that slot
    // reverts and the bundle is dropped. The lock covers every share on the
    // position, including shares that had already matured.
    const carol = new User(provider, payerKp, anchor.web3.Keypair.generate());
    await carol.fundSol();
    await carol.mockSolBalance(100_000 * 1_000_000_000);

    const overdraft = await vault.depositIx(carol, sol(100));
    const tooMany = await vault.withdrawIx(carol, new BN("18446744073709551615"));
    await expectRevert(
      sendTx(
        provider,
        new anchor.web3.Transaction()
          .add(anchor.web3.ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }))
          .add(overdraft)
          .add(tooMany),
        [carol.keypair],
        "same-tx-overdraft"
      ),
      "InsufficientShares"
    );

    const depositIx = await vault.depositIx(carol, sol(100));
    const withdrawIx = await vault.withdrawIx(carol, new BN(1));
    await expectRevert(
      sendTx(
        provider,
        new anchor.web3.Transaction()
          .add(anchor.web3.ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }))
          .add(depositIx)
          .add(withdrawIx),
        [carol.keypair],
        "same-tx-withdraw"
      ),
      "WithdrawDelayActive"
    );

    // Let the first deposit's delay pass, then deposit again. That second
    // deposit locks the shares the first one had already freed.
    await vault.deposit(carol, sol(50));
    const first = Number(
      (await program.account.position.fetch(vault.positionOf(carol))).lastDepositSlot
    );
    const maturedAt = first + WITHDRAW_DELAY_SLOTS;
    if ((await clockSlot(provider.connection)) < maturedAt) {
      await timeTravelToSlot(provider.connection, maturedAt);
    }

    const before = await clockSlot(provider.connection);
    await vault.deposit(carol, sol(50));
    const last = Number(
      (await program.account.position.fetch(vault.positionOf(carol))).lastDepositSlot
    );
    expect(last).to.be.at.least(before);
    // The slot before the delay elapses is still locked. The fork keeps
    // producing slots while surfpool repairs the clock, so only assert the
    // revert when the read slot is still inside the window.
    const unlocksAt = last + WITHDRAW_DELAY_SLOTS;
    const stillLocked = unlocksAt - 1;
    if ((await clockSlot(provider.connection)) < stillLocked) {
      await timeTravelToSlot(provider.connection, stillLocked);
    }
    if ((await clockSlot(provider.connection)) < unlocksAt) {
      const shares = await vault.sharesOf(carol);
      const ix = await vault.withdrawIx(carol, shares);
      await expectRevert(
        sendTx(
          provider,
          new anchor.web3.Transaction()
            .add(anchor.web3.ComputeBudgetProgram.setComputeUnitLimit({ units: 600_000 }))
            .add(ix),
          [carol.keypair],
          "delay-window-withdraw"
        ),
        "WithdrawDelayActive"
      );
    }
    await vault.withdrawAll(carol);
    expect(Number(await vault.sharesOf(carol))).to.equal(0);
  });

  it("a full withdrawal returns the deposited wSOL (± rounding)", async () => {
    const solBefore = await tokenBalance(provider.connection, alice.solAta());
    await vault.withdrawAll(alice);

    const received = BigInt(await tokenBalance(provider.connection, alice.solAta())) - solBefore;
    const deposited = BigInt(sol(500).toString());
    expect(Number(received)).to.be.at.least(Number(deposited) - 1_000); // floor rounding only
    // Upper bound allows accrued KLend borrow interest: the preceding test
    // time-travels the fork clock, and the reserve earns between the
    // deposits and this withdrawal, so the exit can slightly exceed the
    // deposit (1e-3 wSOL of headroom).
    expect(Number(received)).to.be.at.most(Number(deposited) + 1_000_000);
    expect(Number(await vault.sharesOf(alice))).to.equal(0);
    expect(Number(await vault.totalShares())).to.equal(0);
  });

  // ---- the exotic-rate round trip ---------------------------------------

  it("a round trip at the reserve's real off-par rate never loses", async () => {
    // The forked reserve's kTokens sit below par (real interest history), so
    // this exercises floor-rounding at a genuinely exotic rate.
    const amount = sol(1_000);
    const solBefore = await tokenBalance(provider.connection, alice.solAta());
    await vault.deposit(alice, amount);
    await vault.withdrawAll(alice);
    const received = BigInt(await tokenBalance(provider.connection, alice.solAta())) - solBefore;

    const redeemOut = received + BigInt(amount.toString());
    expect(Number(redeemOut)).to.be.at.least(Number(amount) - 1_000);
    expect(Number(redeemOut)).to.be.at.most(Number(amount) + 1_000_000);
  });

  it("floor-rounding at the live rate: minted equals amount × empirical rate", async () => {
    // Probe the live rate with a reference deposit, then verify a differently-
    // sized deposit mints exactly floor(amount × mintedProbe / probeAmount),
    // ± 3e6 raw lamports of internal-accrual allowance.
    const probe = sol(1_000);
    const ct0 = await vault.kTokens();
    await vault.deposit(alice, probe);
    const minted1 = (await vault.kTokens()) - ct0;
    expect(minted1 > 0n).to.be.true;

    const odd = sol(333).add(new BN(123_456)); // deliberately odd size
    const ct1 = await vault.kTokens();
    await vault.deposit(alice, odd);
    const minted2 = (await vault.kTokens()) - ct1;

    const expected = (BigInt(odd.toString()) * minted1) / BigInt(probe.toString());
    const drift = minted2 > expected ? minted2 - expected : expected - minted2;
    expect(Number(drift)).to.be.at.most(3_000_000);
  });

  it("share price is consistent across blocks at the exotic rate", async () => {
    const probe = sol(500);
    const ct0 = await vault.kTokens();
    await vault.deposit(alice, probe);
    const minted1 = (await vault.kTokens()) - ct0;

    await provider.connection.getSlot();
    await provider.connection.getSlot();

    const ct1 = await vault.kTokens();
    await vault.deposit(alice, probe.mul(new BN(2)));
    const minted2 = (await vault.kTokens()) - ct1;

    const drift = minted2 > minted1 * 2n ? minted2 - minted1 * 2n : minted1 * 2n - minted2;
    expect(Number(drift)).to.be.at.most(Number(minted1 / 100n)); // < 1% accrual drift

    await vault.withdrawAll(alice);
  });

  // ---- fees -------------------------------------------------------------

  it("a 1% withdrawal fee is routed to the treasury (then reset)", async () => {
    await vault.setWithdrawFee(alice, 100);

    const treasuryBefore = await tokenBalance(provider.connection, vault.treasury);
    await vault.deposit(alice, sol(10_000));
    await vault.withdrawAll(alice);

    // The exit does not touch the treasury. Fees sit in the vault until collected,
    // so a frozen or self-referential treasury cannot revert the withdrawal.
    expect((await tokenBalance(provider.connection, vault.treasury)).toString())
      .to.equal(treasuryBefore.toString());
    const held = await program.account.vault.fetch(vault.vault);
    expect(Number(held.pendingFees.toString())).to.be.greaterThan(0);

    await vault.collectFees(alice);
    const treasuryDelta = BigInt(await tokenBalance(provider.connection, vault.treasury)) - treasuryBefore;
    const expectedFee = BigInt(sol(10_000)) / 100n; // 1%
    // The redeemed amount includes a little accrued reserve interest, so the
    // collected fee can exceed 1% of the deposit by 1% of that interest.
    expect(Number(treasuryDelta)).to.be.at.least(Number(expectedFee) - 10_000);
    expect(Number(treasuryDelta)).to.be.at.most(Number(expectedFee) + 100_000);
    expect((await program.account.vault.fetch(vault.vault)).pendingFees.toString()).to.equal("0");

    await vault.setWithdrawFee(alice, 0); // restore for the rest of the suite
  });

  it("min_sol_out applies to the payout net of the withdrawal fee", async () => {
    await vault.setWithdrawFee(alice, 500); // 5%
    await vault.deposit(alice, sol(1_000));
    const before = await tokenBalance(provider.connection, alice.solAta());
    await vault.withdrawAll(alice);
    const net = BigInt(await tokenBalance(provider.connection, alice.solAta())) - before;
    expect(Number(net)).to.be.at.least(Number(sol(900))); // sanity: ~95%

    await vault.deposit(alice, sol(1_000));
    // A floor just ABOVE the net payout must revert — even though the GROSS
    // redemption (net / 0.95) clears it. The pre-fix code checked gross and
    // passed here, letting users receive less than their stated floor.
    await expectRevert(
      vault.withdrawAll(alice, { minSolOut: new BN((net + 10n).toString()) }),
      "SlippageExceeded"
    );
    // A floor just below net passes.
    await vault.withdrawAll(alice, { minSolOut: new BN((net - 10n).toString()) });

    await vault.collectFees(alice); // don't leave assessed fees in the vault
    await vault.setWithdrawFee(alice, 0); // restore for the rest of the suite
  });

  it("the fee is capped and an over-the-cap fee reverts", async () => {
    await expectRevert(vault.setWithdrawFee(alice, 10_000), "FeeTooHigh");
  });

  it("the fee treasury cannot be the vault's own wSOL account", async () => {
    await expectRevert(vault.setTreasury(alice, vault.vaultSol), "TreasuryInvalid");
  });

  it("withdrawals do not depend on the fee treasury account", async () => {
    const closableTreasury = await createAccount(
      provider.connection,
      payerKp,
      solMint,
      alice.publicKey,
      anchor.web3.Keypair.generate()
    );
    await vault.setTreasury(alice, closableTreasury);
    await vault.deposit(alice, sol(100));
    await closeAccount(
      provider.connection,
      payerKp,
      closableTreasury,
      alice.publicKey,
      payerKp
    );

    await vault.withdrawAll(alice);
    await vault.setTreasury(alice, treasuryAta);
  });

  it("sweeping when nothing is spare reverts", async () => {
    const collateralMint = new anchor.web3.PublicKey(RESERVE_COLLATERAL_MINT);
    await alice.ensureAta(collateralMint);
    await expectRevert(vault.sweepSurplus(alice, alice.ataFor(collateralMint)), "NothingToSweep");
  });

  // ---- pause & access control -------------------------------------------

  it("a paused vault takes no NEW depositors but services existing ones", async () => {
    await vault.deposit(alice, sol(250));
    await vault.setPaused(alice, true); // TEMPORARILY CLOSED, waiting for an audit

    // A NEW user's first deposit is the position-init path — pause gates it,
    // and the rolled-back `init_if_needed` costs the newcomer nothing.
    const newcomer = new User(provider, payerKp, anchor.web3.Keypair.generate());
    await newcomer.fundSol();
    await newcomer.mockSolBalance(100_000 * 1_000_000_000);
    await expectRevert(vault.deposit(newcomer, sol(250)), "Paused");
    expect(
      await provider.connection.getAccountInfo(vault.positionOf(newcomer))
    ).to.be.null; // nothing was created — the init rolled back with the tx

    // Audit M-1: exits are never blocked — drain while paused. Holders whose
    // position ALREADY HOLDS SHARES also stay in service on the deposit
    // side; the pause gates exactly the share-less (new/drained) positions.
    await vault.deposit(alice, sol(250));
    await vault.withdrawAll(alice);
    // A fully drained position (0 shares) is pause-gated too — only fresh
    // stakes are shut down while TEMPORARILY CLOSED.
    await expectRevert(vault.deposit(alice, sol(250)), "Paused");
    await vault.setPaused(alice, false);
    expect((await program.account.vault.fetch(vault.vault)).paused).to.be.false;
    await vault.deposit(alice, sol(250)); // re-opened: deposits flow again

    // Leave the suite where the rewards section expects it: pools both
    // empty-drained (total_shares == 0 between here and the first rewards
    // test — otherwise emissions accrue over whole inter-test window of
    // fork slots and the exact reward-math assertions blow up).
    await vault.withdrawAll(alice);
  });

  it("only the authority can pause", async () => {
    const impostor = new User(provider, payerKp, anchor.web3.Keypair.generate());
    await impostor.fundSol();
    await expectRevert(
      vault.setPaused(impostor, true, [impostor.keypair]),
      "ConstraintHasOne"
    );
  });

  it("only the canonical clock sysvar drives program timing", async () => {
    // Audit H-1: reward timing reads the clock account; a fake one must be
    // rejected, otherwise emissions could be fast-forwarded or frozen.
    // pass the reserve account in the clock slot — the address constraint
    // on the clock account must reject it before any reward math runs.
    await expectRevert(
      vault.deposit(alice, sol(250), { clock: new anchor.web3.PublicKey(SOL_RESERVE) }),
      "ConstraintAddress"
    );
  });

  it("reference math: realized APY annualization uses wall-clock time", () => {
    expect(annualizeApy(1.03, 1.0, SECONDS_PER_YEAR)).to.be.closeTo(0.03, 1e-6);
    expect(annualizeApy(1.025, 1.0, 86_400)).to.be.closeTo(Math.pow(1.025, 365) - 1, 1e-6);
  });

  // ---- rewards ----------------------------------------------------------

  it("the admin opens a reward stream and funds its treasury", async () => {
    const until = (await clockSlot(provider.connection)) + 100_000_000;
    ({ rewardCfg, rewardTreasury } = await vault.initializeReward(
      alice, rewardMint, EMISSIONS_PER_SLOT, until
    ));

    await vault.fundRewards(alice, rewardMint, reward(50_000));
    expect((await tokenBalance(provider.connection, rewardTreasury)).toString())
      .to.equal(reward(50_000).toString());
  });

  it("a second reward stream on the same vault reverts (single-stream)", async () => {
    // deposit/withdraw carry exactly one reward config account, so a second
    // stream would make its checkpoints advisory again — rejected on-chain.
    const mint2 = await createMint(provider.connection, payerKp, alice.publicKey, null, 6);
    await expectRevert(
      vault.initializeReward(alice, mint2, EMISSIONS_PER_SLOT, (await clockSlot(provider.connection)) + 1_000),
      "RewardStreamExists"
    );
  });

  it("a lone staker earns exactly emissions × blocks staked", async () => {
    const s0 = await clockSlot(provider.connection);
    await vault.deposit(alice, sol(10_000), { rewardCfg });
    const s1 = await clockSlot(provider.connection);

    const before = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    const claimed = Number((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - before);

    const slots = s1 - s0;
    expect(claimed).to.be.at.least((slots - 2) * EMISSIONS_PER_SLOT);
    expect(claimed).to.be.at.most((slots + 3) * EMISSIONS_PER_SLOT);
  });

  it("claiming with nothing accrued reverts", async () => {
    // Zero the emissions first: the next block otherwise accrues dust.
    await vault.setEmissions(alice, rewardMint, 0, (await clockSlot(provider.connection)) + 100_000_000);
    await vault.claimRewards(alice, rewardMint); // drain
    await expectRevert(vault.claimRewards(alice, rewardMint), "NothingToClaim");
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, (await clockSlot(provider.connection)) + 100_000_000);
  });

  it("a late depositor cannot farm rewards earned before their block", async () => {
    // Exit (checkpointed), then let a real backlog build while holding zero
    // shares (fork slots advance in real time, so a sleep builds it).
    await vault.withdrawAll(alice, { rewardCfg });
    const backlogStart = await clockSlot(provider.connection);
    await sleep(8000);
    const backlogSlots = (await clockSlot(provider.connection)) - backlogStart;
    expect(backlogSlots).to.be.at.least(8);

    // Re-enter and claim immediately: only the deposit → claim window pays.
    // Everything is measured in clock-sysvar slots — the same source the
    // program accrues with (RPC getSlot drifts a few slots on surfpool).
    const slot0 = await clockSlot(provider.connection);
    await vault.deposit(alice, sol(10_000), { rewardCfg });
    const before = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    const sniped = Number((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - before);
    const slot1 = await clockSlot(provider.connection);

    // Anti-snipe property: payout covers only the deposit → claim window,
    // and only a small fraction of what a full-backlog staker would earn.
    expect(sniped).to.be.at.most((slot1 - slot0 + 4) * EMISSIONS_PER_SLOT);
    expect(sniped).to.be.lessThan(backlogSlots * EMISSIONS_PER_SLOT);
  });

  it("two stakers split emissions strictly by time in the pool", async () => {
    const sA = await clockSlot(provider.connection);
    await vault.deposit(alice, sol(10_000), { rewardCfg });
    // Ensure the clock REALLY advances between the two deposits: on a
    // loaded fork the whole test can fit inside one clock slot, collapsing
    // "strictly by time" into sub-slot floor noise (bob 333 vs alice 0).
    const sB = await clockSlot(provider.connection);
    while ((await clockSlot(provider.connection)) < sB + 2) {
      await sleep(600);
    }
    await vault.deposit(bob, sol(10_000), { rewardCfg });
    const sEnd = await clockSlot(provider.connection);

    const b0 = await tokenBalance(provider.connection, bob.rewardAta(rewardMint));
    await vault.claimRewards(bob, rewardMint);
    const bClaimed = Number((await tokenBalance(provider.connection, bob.rewardAta(rewardMint))) - b0);

    const a0 = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    const aClaimed = Number((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - a0);

    expect(aClaimed).to.be.greaterThan(bClaimed);
    const window = sEnd - sA;
    expect(aClaimed + bClaimed).to.be.at.most((window + 4) * EMISSIONS_PER_SLOT);
    expect(aClaimed + bClaimed).to.be.at.least((window - 2) * EMISSIONS_PER_SLOT);

    // Bob carries the section from here: top him up so the remaining
    // exits and window tests run against the larger, still-staked side.
    await vault.deposit(bob, sol(10_000), { rewardCfg });
  });

  it("omitting the reward config while a stream is live reverts (enforced checkpoints)", async () => {
    // 2026-10-18 fix: the checkpoint used to be a client-optional account.
    // A late depositor could omit it on deposit and then claim
    // current_shares × (accumulator − paid_since_0), farming the whole
    // backlog accrued before their shares existed. Omission is now rejected.
    await expectRevert(vault.deposit(alice, sol(250)), "RewardCheckpointRequired");
    await expectRevert(vault.withdrawAll(alice), "RewardCheckpointRequired");
  });

  it("an emptied position can be closed for rent", async () => {
    // Exit (checkpointed), sweep any dust claim (it may be a no-op if the
    // withdraw and claim land in the same slot), then close.
    await vault.withdrawAll(alice, { rewardCfg });
    await vault.claimRewards(alice, rewardMint).catch(() => {});

    await vault.closePosition(alice);
    expect(await provider.connection.getAccountInfo(vault.positionOf(alice))).to.be.null;
  });

  it("the reward treasury is locked while emissions are live", async () => {
    await expectRevert(vault.recoverRewards(alice, rewardMint), "WindowActive");
  });

  it("the reward treasury is recoverable once emissions end", async () => {
    // Bob is still staked. Recovery accrues through the end of the window and
    // must leave his uncheckpointed earnings in the treasury.
    const until = (await clockSlot(provider.connection)) + 2;
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, until);
    for (let i = 0; i < 20 && (await clockSlot(provider.connection)) < until; i++) {
      await sleep(400);
    }
    expect(await clockSlot(provider.connection)).to.be.at.least(until);

    const treasuryBefore = await tokenBalance(provider.connection, rewardTreasury);
    const payerBefore = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.recoverRewards(alice, rewardMint);

    const cfg: any = await program.account.rewardVault.fetch(rewardCfg);
    const liability = BigInt(cfg.emittedLiability.toString());
    const left = await tokenBalance(provider.connection, rewardTreasury);
    expect(left.toString()).to.equal(liability.toString());
    expect(left > 0n).to.be.true;
    expect(left < treasuryBefore).to.be.true;
    expect(Number((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - payerBefore))
      .to.equal(Number(treasuryBefore - left));

    const b0 = await tokenBalance(provider.connection, bob.rewardAta(rewardMint));
    await vault.claimRewards(bob, rewardMint);
    const claimed = (await tokenBalance(provider.connection, bob.rewardAta(rewardMint))) - b0;
    expect(claimed > 0n).to.be.true;
    expect(claimed <= left).to.be.true;
  });

  it("recovery is capped at the surplus: promised rewards stay claimable", async () => {
    // Recover accrues through the end of the window, then pays only the
    // balance above emitted_liability. Uncheckpointed earnings are part of
    // that liability, so they stay funded for a later claim.
    await mintTo(provider.connection, payerKp, rewardMint, alice.rewardAta(rewardMint), payerKp, 100_000 * 1e6);

    const openUntil = (await clockSlot(provider.connection)) + 500;
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, openUntil);
    for (let i = 0; i < 20 && (await clockSlot(provider.connection)) < openUntil - 497; i++) {
      await sleep(400);
    }
    // Close the window. This accrue folds the open interval into the index
    // and into emitted_liability, not into bob.pending.
    const until = (await clockSlot(provider.connection)) + 2;
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, until);
    for (let i = 0; i < 20 && (await clockSlot(provider.connection)) < until; i++) {
      await sleep(400);
    }
    expect(await clockSlot(provider.connection)).to.be.at.least(until);

    // Checkpoint bob through the end of the window. Accrue past `until` is zero.
    await vault.deposit(bob, sol(1), { rewardCfg });

    const bobPos: any = await program.account.position.fetch(vault.positionOf(bob));
    const promised = BigInt(bobPos.pendingRewards.toString());
    const cfg: any = await program.account.rewardVault.fetch(rewardCfg);
    const liability = BigInt(cfg.emittedLiability.toString());
    const treasuryNow = await tokenBalance(provider.connection, rewardTreasury);
    expect(promised > 0n).to.be.true;
    expect(treasuryNow < liability).to.be.true;
    await expectRevert(vault.recoverRewards(alice, rewardMint), "NothingToRecover");

    const topUp = liability - treasuryNow + 1000n;
    await vault.fundRewards(alice, rewardMint, new BN(topUp.toString()));
    const adminBefore = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.recoverRewards(alice, rewardMint);
    expect(((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - adminBefore).toString())
      .to.equal("1000");
    expect((await tokenBalance(provider.connection, rewardTreasury)).toString())
      .to.equal(liability.toString());

    const b0 = await tokenBalance(provider.connection, bob.rewardAta(rewardMint));
    await vault.claimRewards(bob, rewardMint);
    expect(((await tokenBalance(provider.connection, bob.rewardAta(rewardMint))) - b0).toString())
      .to.equal(promised.toString());
    // Per-user floor dust can remain inside the liability and is not recoverable.
    expect((await tokenBalance(provider.connection, rewardTreasury)).toString())
      .to.equal((liability - promised).toString());
  });

  it("unpayable pending rewards do not lock the position rent", async () => {
    // The previous claim paid bob in full and left only rounding dust in the
    // treasury. Re-open a short window, withdraw so the checkpoint saves a
    // pending balance larger than that dust, then pay the dust down to zero.
    const until = (await clockSlot(provider.connection)) + 40;
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, until);
    for (let i = 0; i < 20 && (await clockSlot(provider.connection)) < until - 30; i++) {
      await sleep(400);
    }
    expect(await clockSlot(provider.connection)).to.be.below(until);
    await vault.withdrawAll(bob, { rewardCfg });

    const pos: any = await program.account.position.fetch(vault.positionOf(bob));
    const pending = BigInt(pos.pendingRewards.toString());
    const treasury = await tokenBalance(provider.connection, rewardTreasury);
    expect(pending > treasury).to.be.true;
    if (treasury > 0n) {
      await vault.claimRewards(bob, rewardMint);
      expect((await tokenBalance(provider.connection, rewardTreasury)).toString()).to.equal("0");
    }

    // Closing without proving the treasury is empty is rejected…
    await expectRevert(vault.closePosition(bob), "MalformedRewardAccounts");
    // …and with the (empty) pair passed, the pending rewards are forgiven.
    await vault.closePosition(bob, { rewardCfg, rewardTreasury });
    expect(await provider.connection.getAccountInfo(vault.positionOf(bob))).to.be.null;
  });

  it("restarting expired emissions does not reward the inactive gap", async () => {
    const expiredAt = (await clockSlot(provider.connection)) + 10;
    await vault.setEmissions(alice, rewardMint, 0, expiredAt);
    await vault.fundRewards(alice, rewardMint, new BN(1_000_000));
    await timeTravelToSlot(provider.connection, expiredAt + 100);

    // This deposit must not earn anything before the later restart.
    await vault.deposit(alice, sol(10), { rewardCfg });
    const restartBefore = await clockSlot(provider.connection);
    await vault.setEmissions(alice, rewardMint, EMISSIONS_PER_SLOT, restartBefore + 1_000);
    const restartAfter = await clockSlot(provider.connection);
    const cfg: any = await program.account.rewardVault.fetch(rewardCfg);
    const restartCheckpoint = Number(cfg.lastUpdateSlot.toString());

    const before = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    const afterClaim = await clockSlot(provider.connection);
    const paid = (await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - before;
    const maximumPostRestartPayout = BigInt(afterClaim - restartBefore) * BigInt(EMISSIONS_PER_SLOT);

    expect(restartCheckpoint).to.be.at.least(restartBefore);
    expect(restartCheckpoint).to.be.at.most(restartAfter);
    expect(paid <= maximumPostRestartPayout).to.be.true;
  });

  // ---- direct reward operations (real code, shipped disabled) -----------

  it("add_rewards/grant_rewards are real but disabled for now", async () => {
    await expectRevert(vault.addRewards(alice, rewardMint, new BN(1_000_000)), "RewardOpsDisabled");
    await expectRevert(vault.grantRewards(alice, alice, rewardMint, new BN(1_000_000)), "RewardOpsDisabled");
    // Only the authority holds the switch.
    await expectRevert(vault.setRewardOpsDisabled(bob, false), "ConstraintHasOne");
  });

  it("once the authority enables them, rewards can be added and granted", async () => {
    // Freeze real emissions and drain alice's pending so the grant claim
    // below can be asserted to the raw unit.
    await vault.setEmissions(alice, rewardMint, 0, (await clockSlot(provider.connection)) + 1_000_000);
    await vault.claimRewards(alice, rewardMint).catch(() => { /* may be NothingToClaim */ });

    await vault.setRewardOpsDisabled(alice, false);

    // add_rewards is for the reward mint's mint authority only; bob is not it.
    await expectRevert(vault.addRewards(bob, rewardMint, new BN(1_000_000)), "NotMintAuthority");

    const topped = new BN(25_000_000);
    const treasuryBefore = await tokenBalance(provider.connection, rewardTreasury);
    await vault.addRewards(alice, rewardMint, topped);
    expect(((await tokenBalance(provider.connection, rewardTreasury)) - treasuryBefore).toString())
      .to.equal(topped.toString());

    // grant_rewards stages an exact claimable balance, paid by the normal
    // claim path (real emissions are frozen at rate 0 above).
    const granted = new BN(12_345_678);
    const aliceBefore = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.grantRewards(alice, alice, rewardMint, granted);
    await vault.claimRewards(alice, rewardMint);
    expect(((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - aliceBefore).toString())
      .to.equal(granted.toString());

    // Disabling again re-seals both operations (back to ship state).
    await vault.setRewardOpsDisabled(alice, true);
    await expectRevert(vault.addRewards(alice, rewardMint, new BN(1_000_000)), "RewardOpsDisabled");
    await expectRevert(vault.grantRewards(alice, alice, rewardMint, new BN(1_000_000)), "RewardOpsDisabled");
  });

  it("zero-amount add/grant reverts", async () => {
    await vault.setRewardOpsDisabled(alice, false);
    await expectRevert(vault.addRewards(alice, rewardMint, new BN(0)), "ZeroAmount");
    await expectRevert(vault.grantRewards(alice, alice, rewardMint, new BN(0)), "ZeroAmount");
  });

  it("rewards can be granted to any staker, not just the authority", async () => {
    // Bob re-enters the pool (the emission rate is frozen at 0, so his
    // checkpoint earns nothing extra and the grant is his exact claimable).
    await vault.deposit(bob, sol(10), { rewardCfg });
    const granted = new BN(7_654_321);
    await vault.grantRewards(alice, bob, rewardMint, granted);
    const bobBefore = await tokenBalance(provider.connection, bob.rewardAta(rewardMint));
    await vault.claimRewards(bob, rewardMint);
    expect(((await tokenBalance(provider.connection, bob.rewardAta(rewardMint))) - bobBefore).toString())
      .to.equal(granted.toString());
  });

  it("a grant beyond the treasury pays partially and keeps the remainder owed", async () => {
    const treasury = await tokenBalance(provider.connection, rewardTreasury);
    const beyond = new BN(treasury.toString()).add(new BN(1_000_000));
    await vault.grantRewards(alice, alice, rewardMint, beyond);

    // The claim pays everything the treasury holds…
    const aliceBefore = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    expect(((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - aliceBefore).toString())
      .to.equal(treasury.toString());
    expect((await tokenBalance(provider.connection, rewardTreasury)).toString()).to.equal("0");
    // …and the unpayable remainder stays owed on the position.
    const pos: any = await program.account.position.fetch(vault.positionOf(alice));
    expect(BigInt(pos.pendingRewards.toString())).to.equal(1_000_000n);

    // Topping the pool up later settles the debt exactly.
    await vault.addRewards(alice, rewardMint, new BN(1_500_000));
    await vault.claimRewards(alice, rewardMint);
    expect(((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - aliceBefore).toString())
      .to.equal(new BN(treasury.toString()).add(new BN(1_000_000)).toString());
    expect((await tokenBalance(provider.connection, rewardTreasury)).toString()).to.equal("500000");
  });

  it("disabling the ops never gates existing claims", async () => {
    // Refill first (the previous test drained the treasury to dust).
    await vault.addRewards(alice, rewardMint, new BN(10_000_000));
    const granted = new BN(2_000_000);
    await vault.grantRewards(alice, alice, rewardMint, granted);
    await vault.setRewardOpsDisabled(alice, true); // back to ship state
    const aliceBefore = await tokenBalance(provider.connection, alice.rewardAta(rewardMint));
    await vault.claimRewards(alice, rewardMint);
    expect(((await tokenBalance(provider.connection, alice.rewardAta(rewardMint))) - aliceBefore).toString())
      .to.equal(granted.toString());
    await expectRevert(vault.addRewards(alice, rewardMint, new BN(1_000_000)), "RewardOpsDisabled");
  });

  // ---- authority handover -----------------------------------------------

  it("authority handover takes two steps: propose, then accept", async () => {
    const next = new User(provider, payerKp, anchor.web3.Keypair.generate());
    await next.fundSol();

    await vault.proposeAuthority(alice, next.publicKey);

    const impostor = new User(provider, payerKp, anchor.web3.Keypair.generate());
    await impostor.fundSol();
    await expectRevert(vault.acceptAuthority(impostor), "NotPendingAuthority");

    await vault.acceptAuthority(next);
    const v = await program.account.vault.fetch(vault.vault);
    expect(v.authority.equals(next.publicKey)).to.be.true;
    expect(v.pendingAuthority.equals(anchor.web3.PublicKey.default)).to.be.true;
  });
});
