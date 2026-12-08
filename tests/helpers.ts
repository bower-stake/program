/**
 * Shared test infrastructure for the Bower suites.
 *
 * Everything that is not a test assertion lives here:
 *   - the mainnet fixture (real KLend deployment addresses),
 *   - wallet/provider construction,
 *   - a `User` abstraction (keypair + mocked wSOL balance + derived accounts),
 *   - a `VaultUnderTest` driver exposing human operations
 *     (`vault.deposits(alice, sol(1_000))`, `vault.sharesOf(alice)`, ...),
 *   - revert-code-aware `expectRevert`,
 *   - token-balance / clock-slot / APY helpers.
 *
 * wSOL balances are MOCKED: surfpool clones mainnet state, so tests write
 * funded 165-byte SPL token accounts straight into fork state via
 * `surfnet_setAccount` (wrapping real fork SOL would work too, but mocking
 * keeps the funding path identical for every mint).
 */

import * as anchor from "@coral-xyz/anchor";
import { BN, Program } from "@coral-xyz/anchor";
import { expect } from "chai";
import bs58 from "bs58";
import fs from "fs";
import os from "os";
import path from "path";
import {
  TOKEN_PROGRAM_ID,
  ASSOCIATED_TOKEN_PROGRAM_ID,
  getAssociatedTokenAddressSync,
  createAssociatedTokenAccountInstruction,
} from "@solana/spl-token";
import type { Bower } from "../target/types/bower";

// ---------------------------------------------------------------------------
// Mainnet fixture — real KLend deployment, verified 2026-10-08/09 via
// @kamino-finance/klend-sdk against api.mainnet-beta.solana.com.
// ---------------------------------------------------------------------------

export const KLEND_PROGRAM = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";
export const WSOL_MINT = "So11111111111111111111111111111111111111112";
export const LENDING_MARKET = "7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF";
export const LENDING_MARKET_AUTHORITY = "9DrvZvyWh1HuAoZxvYWMvkf2XCzryCpGgHqrMjyDWpmo";
/** The biggest SOL pool on Kamino (main SOL/BTC market, ~2.9M SOL supplied,
 *  ~340k SOL available, 10M SOL deposit limit — plenty of headroom). */
export const SOL_RESERVE = "d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q";
export const RESERVE_LIQUIDITY_SUPPLY = "GafNuUXj9rxGLn4y79dPu6MHSuPWeJR6UtTWuexpGh3U";
export const RESERVE_COLLATERAL_MINT = "2UywZrUdyqs5vDchy7fKQJKau2RVyuzBev2XKGPDSiX1";
export const RESERVE_COLLATERAL_SUPPLY = "8NXMyRD91p3nof61BTkJvrfpGTASHygz1cUvc3HvwyGS"; // fixture-warmed only; NOT in the verified KLend deposit/redeem layouts

/** wSOL has 9 decimals — `sol(250)` is a 250-SOL amount in raw lamports. */
export const sol = (whole: number): BN => new BN(whole).mul(new BN(1_000_000_000));

/** Keep in step with `WITHDRAW_DELAY_SLOTS` in `programs/bower/src/state.rs`. */
export const WITHDRAW_DELAY_SLOTS = 5;

/** Seconds in a 365-day year, used with Clock/RPC Unix timestamps for APY math. */
export const SECONDS_PER_YEAR = 31_536_000;

// ---------------------------------------------------------------------------
// Revert assertions.
// ---------------------------------------------------------------------------

/** Vault errors (declaration order in error.rs) + anchor builtins the suite
 *  can trigger. Simulation failures sometimes arrive unparsed, so expectRevert
 *  also matches the raw `custom program error: 0x…` message. */
export const REVERT = {
  // vault custom errors
  Paused: 6000,
  ZeroAmount: 6001,
  ZeroMinted: 6002,
  SlippageExceeded: 6003,
  FeeTooHigh: 6004,
  Overflow: 6005,
  KaminoProgramInvalid: 6006,
  WrongReserveMint: 6007,
  EmissionsWindowInvalid: 6008,
  RewardMintNotAllowed: 6009,
  MalformedRewardAccounts: 6010,
  RewardConfigMismatch: 6011,
  NothingToClaim: 6012,
  InsufficientShares: 6013,
  PositionNotEmpty: 6014,
  ClockSysvarInvalid: 6015,
  EmissionsCapExceeded: 6016,
  NotPendingAuthority: 6017,
  WindowActive: 6018,
  RewardCheckpointRequired: 6019,
  NoRewardStream: 6020,
  RewardMintMismatch: 6021,
  RewardStreamExists: 6022,
  NothingToRecover: 6023,
  KaminoAccountInvalid: 6024,
  CollateralMintInvalid: 6025,
  CtokenMintMismatch: 6026,
  LedgerInconsistent: 6027,
  TreasuryInvalid: 6028,
  NothingToSweep: 6029,
  WithdrawDelayActive: 6030,
  RewardOpsDisabled: 6031,
  NotMintAuthority: 6032,
  // anchor builtins
  // anchor builtins
  ConstraintHasOne: 2001,
  ConstraintAddress: 2012,
  ConstraintSeeds: 2006,
} as const;
export type RevertReason = keyof typeof REVERT;

/** Assert that `promise` rejects with the given program error — either parsed
 *  by anchor or visible as `custom program error: 0x…` in the raw message. */
export async function expectRevert(promise: Promise<any>, reason: RevertReason) {
  const num = REVERT[reason];
  try {
    await promise;
    throw new Error(`expected transaction to revert with ${reason}`);
  } catch (err: any) {
    if (err.error?.errorCode?.code === reason) return;
    const hex = "0x" + num.toString(16);
    if (typeof err.message === "string" && err.message.includes(hex)) return;
    throw new Error(
      `expected ${reason} (${hex}), got: ${String(err.message ?? err).slice(0, 200)}`
    );
  }
}

// ---------------------------------------------------------------------------
// Wallet / provider / transaction plumbing.
// ---------------------------------------------------------------------------

/** The main suite payer — MUST be the program's ALLOWED_INITIALIZER (the
 * on-chain `initialize` rejects anyone else) and the vault authority. Route:
 * `keys/admin.json` (the production route, mirroring scripts/mainnet wallet
 * routing), with a legacy fallback to ~/.config/solana/id.json. surfpool's
 * genesis airdrop must fund the same key (simnet.sh passes `-a <admin>`),
 * and `initialize` failing with UnauthorizedInitializer here always means
 * the payer is not the designated deployer. */
export function loadPayerKeypair(): anchor.web3.Keypair {
  const adminKey = path.join(process.cwd(), "keys", "admin.json");
  if (fs.existsSync(adminKey)) {
    return anchor.web3.Keypair.fromSecretKey(new Uint8Array(JSON.parse(fs.readFileSync(adminKey, "utf8"))));
  }
  console.warn("  [suite] keys/admin.json not found — falling back to ~/.config/solana/id.json");
  return anchor.web3.Keypair.fromSecretKey(
    new Uint8Array(JSON.parse(fs.readFileSync(os.homedir() + "/.config/solana/id.json", "utf8")))
  );
}

/** Anchor provider whose wallet uses partialSign (a full sign() would wipe
 *  co-signers' partial signatures). */
export function makeProvider(payerKp: anchor.web3.Keypair): anchor.AnchorProvider {
  const connection = new anchor.web3.Connection(
    process.env.ANCHOR_PROVIDER_URL || "http://127.0.0.1:8899"
  );
  const wallet = {
    publicKey: payerKp.publicKey,
    signTransaction: async (tx: anchor.web3.Transaction) => {
      tx.partialSign(payerKp);
      return tx;
    },
    signAllTransactions: async (txs: anchor.web3.Transaction[]) => {
      txs.forEach((t) => t.partialSign(payerKp));
      return txs;
    },
  };
  return new anchor.AnchorProvider(connection, wallet as any, { commitment: "confirmed" });
}

/** Send a transaction, printing KLend's failure logs if it reverts. */
export async function sendTx(
  provider: anchor.AnchorProvider,
  tx: anchor.web3.Transaction,
  signers: anchor.web3.Keypair[] = [],
  label = ""
) {
  // Transient fork/datasource failures worth resubmitting: the lazy-fork
  // fetch from the remote RPC can fail mid-suite (rate limits, blips), and
  // a stalled fork answers "already been processed" for a transaction that
  // actually landed (e.g. while it repairs the clock after a time travel).
  // Program-level errors (simulation with logs, slippage, custom codes) are
  // deterministic — never retry those.
  const transient = (msg: string) =>
    msg.includes("Failed to fetch accounts from remote") ||
    msg.includes("error sending request") ||
    msg.includes("Transaction verification failed") ||
    msg.includes("already been processed");

  let lastErr: any;
  for (let attempt = 0; attempt < 4; attempt++) {
    try {
      return await provider.sendAndConfirm(tx, signers, { commitment: "confirmed" });
    } catch (err: any) {
      lastErr = err;
      const msg = String(err.message);
      if (!transient(msg)) {
        console.log(`TX FAILED${label ? ` (${label})` : ""}: ${msg.slice(0, 160)}`);
        for (const l of err.logs ?? []) console.log("  " + l);
        throw err;
      }
      if (msg.includes("already been processed") && tx.signature) {
        // The transaction landed but the confirmation was lost. Poll its
        // signature and treat the send as successful.
        const sig = bs58.encode(tx.signature);
        const deadline = Date.now() + 30_000;
        while (Date.now() < deadline) {
          const status = await provider.connection
            .getSignatureStatus(sig, { searchTransactionHistory: true })
            .catch(() => null);
          const v = status?.value;
          if (v && (v.confirmationStatus === "confirmed" || v.confirmationStatus === "finalized")) {
            return sig;
          }
          await new Promise((r) => setTimeout(r, 500));
        }
      }
      // Fresh blockhash + brief backoff, then resubmit.
      tx.recentBlockhash = undefined as any;
      await new Promise((r) => setTimeout(r, 2_000));
    }
  }
  console.log(`TX FAILED${label ? ` (${label})` : ""} after retries: ${String(lastErr.message).slice(0, 160)}`);
  for (const l of lastErr.logs ?? []) console.log("  " + l);
  throw lastErr;
}

// ---------------------------------------------------------------------------
// Small chain helpers.
// ---------------------------------------------------------------------------

export function pda(seeds: (Buffer | anchor.web3.PublicKey)[], programId: anchor.web3.PublicKey) {
  return anchor.web3.PublicKey.findProgramAddressSync(
    seeds.map((s) => (s instanceof anchor.web3.PublicKey ? s.toBuffer() : s)),
    programId
  )[0];
}

/** Raw token amount (u64 LE at offset 64) of a classic SPL token account. */
export async function tokenBalance(
  connection: anchor.web3.Connection,
  tokenAccount: anchor.web3.PublicKey
): Promise<bigint> {
  const info = await connection.getAccountInfo(tokenAccount);
  expect(info, `token account ${tokenAccount} missing`).to.not.be.null;
  return BigInt("0x" + Buffer.from(info!.data).subarray(64, 72).reverse().toString("hex"));
}

/** The clock sysvar's slot. On surfpool it can run ahead of RPC getSlot(),
 *  and the program reads the same source — assert timing against this. */
export async function clockSlot(connection: anchor.web3.Connection): Promise<number> {
  const info = await connection.getAccountInfo(anchor.web3.SYSVAR_CLOCK_PUBKEY);
  const d = Buffer.from(info!.data);
  return d.readUInt32LE(4) * 2 ** 32 + d.readUInt32LE(0);
}

/** Move the fork clock to an absolute slot. Surfpool's `absoluteSlot` is the
 *  same field the program reads from the clock sysvar.
 *
 *  surfpool 1.6 leaves the epoch slot index in that sysvar until the next
 *  block, about two seconds later. A program read in that window sees a slot
 *  in the tens of thousands and treats a fresh deposit as still locked, so
 *  this waits until the sysvar shows the absolute slot. */
export async function timeTravelToSlot(connection: anchor.web3.Connection, slot: number) {
  const res = await fetch(connection.rpcEndpoint, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "surfnet_timeTravel",
      params: [{ absoluteSlot: slot }],
    }),
  });
  const j: any = await res.json();
  if (j.error) throw new Error("surfnet_timeTravel failed: " + JSON.stringify(j.error));
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline) {
    try {
      if ((await clockSlot(connection)) >= slot) return;
    } catch {
      // The clock account can blip while the fork applies the jump.
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  throw new Error(`clock sysvar did not reach slot ${slot}`);
}

/** Annualize a realized price window using its wall-clock duration in seconds. */
export function annualizeApy(priceEnd: number, priceStart: number, secondsElapsed: number) {
  return Math.pow(priceEnd / priceStart, SECONDS_PER_YEAR / secondsElapsed) - 1;
}

// ---------------------------------------------------------------------------
// Users.
// ---------------------------------------------------------------------------

export class User {
  constructor(
    readonly provider: anchor.AnchorProvider,
    readonly payerKp: anchor.web3.Keypair,
    readonly keypair: anchor.web3.Keypair
  ) {}

  get publicKey() {
    return this.keypair.publicKey;
  }

  /** True if this user is the provider wallet (already signs every tx). */
  get isPayer() {
    return this.keypair.publicKey.equals(this.payerKp.publicKey);
  }

  solAta() {
    return this.ataFor(pub(WSOL_MINT));
  }

  rewardAta(rewardMint: anchor.web3.PublicKey) {
    return this.ataFor(rewardMint);
  }

  positionOf(vault: anchor.web3.PublicKey, programId: anchor.web3.PublicKey) {
    return pda([Buffer.from("position"), vault, this.keypair.publicKey], programId);
  }

  /** Create the user's ATA for a mint if it doesn't exist (paid by payer). */
  async ensureAta(mint: anchor.web3.PublicKey) {
    await this.provider
      .sendAndConfirm(
        new anchor.web3.Transaction().add(
          createAssociatedTokenAccountInstruction(
            this.payerKp.publicKey,
            this.ataFor(mint),
            this.keypair.publicKey,
            mint,
            TOKEN_PROGRAM_ID,
            ASSOCIATED_TOKEN_PROGRAM_ID
          )
        )
      )
      .catch(() => { /* already exists */ });
  }

  ataFor(mint: anchor.web3.PublicKey) {
    return getAssociatedTokenAddressSync(mint, this.keypair.publicKey);
  }

  /** Give this user SOL for fees (transferred from the payer — no faucet). */
  async fundSol(lamports = 100_000_000) {
    await this.provider.sendAndConfirm(
      new anchor.web3.Transaction().add(
        anchor.web3.SystemProgram.transfer({
          fromPubkey: this.payerKp.publicKey,
          toPubkey: this.keypair.publicKey,
          lamports,
        })
      )
    );
  }

  /** Ensure the wSOL ATA exists, then overwrite its data with a funded
   *  balance on the fork. This is how tests "get" wSOL.
   *
   *  The mock MUST replicate real wSOL accounts: token accounts of the
   *  native mint are always NATIVE (`is_native = Some(rent_exempt)`) with
   *  `lamports = rent + amount`, and the token program moves lamports along
   *  with the tokens when the SOURCE is native. A non-native mock would
   *  leave the vault's (native) wSOL account with `amount > lamports`, and
   *  KLend's transferChecked out of it then breaks the runtime's
   *  lamport-conservation check (UnbalancedInstruction). */
  async mockSolBalance(amount: number) {
    const mint = pub(WSOL_MINT);
    const ata = this.solAta();
    await this.provider
      .sendAndConfirm(
        new anchor.web3.Transaction().add(
          createAssociatedTokenAccountInstruction(
            this.payerKp.publicKey,
            ata,
            this.keypair.publicKey,
            mint,
            TOKEN_PROGRAM_ID,
            ASSOCIATED_TOKEN_PROGRAM_ID
          )
        )
      )
      .catch(() => { /* already exists */ });

    // 165-byte SPL token account: mint(32) owner(32) amount(8) delegate_tag(4)
    // delegate(32) state(1)@108 is_native(12)@109 delegated_amount(8)@121
    // close(36)@129. Native wSOL account: is_native = Some(rent reserve).
    const RENT = 2_039_280;
    const data = Buffer.alloc(165);
    data.set(mint.toBuffer(), 0);
    data.set(this.keypair.publicKey.toBuffer(), 32);
    data.writeBigUInt64LE(BigInt(amount), 64);
    data[108] = 1; // state = initialized
    data.writeUInt32LE(1, 109); // is_native = Some(..)
    data.writeBigUInt64LE(BigInt(RENT), 113); // ..rent reserve
    const res = await fetch(this.provider.connection.rpcEndpoint, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "surfnet_setAccount",
        params: [
          ata.toBase58(),
          { lamports: RENT + amount, data: data.toString("hex"), owner: TOKEN_PROGRAM_ID.toBase58(), executable: false },
        ],
      }),
    });
    const j: any = await res.json();
    if (j.error) throw new Error("surfnet_setAccount failed: " + JSON.stringify(j.error));

    // Verify the write actually landed; retry a few times otherwise (the
    // fork occasionally materializes the account as an empty default when
    // the mainnet datasource is down, racing the override).
    const expected = BigInt(amount);
    const rpcBody = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "surfnet_setAccount",
      params: [
        ata.toBase58(),
        { lamports: RENT + amount, data: data.toString("hex"), owner: TOKEN_PROGRAM_ID.toBase58(), executable: false },
      ],
    });
    for (let i = 0; i < 10; i++) {
      const bal = await tokenBalance(this.provider.connection, ata).catch(() => -1n);
      if (bal === expected) return;
      await new Promise((r) => setTimeout(r, 500));
      await fetch(this.provider.connection.rpcEndpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: rpcBody,
      });
    }
    const final = await tokenBalance(this.provider.connection, ata).catch(() => -1n);
    throw new Error(`mock wSOL balance did not stick (got ${final}, wanted ${expected})`);
  }
}

/** The main-payer user (surfpool-airdropped wallet). */
export function payerUser(provider: anchor.AnchorProvider): User {
  const kp = loadPayerKeypair();
  return new User(provider, kp, kp);
}

/** A fresh second user with SOL for fees, funded from the payer. */
export async function freshUser(provider: anchor.AnchorProvider, payer: User): Promise<User> {
  const user = new User(provider, payer.payerKp, anchor.web3.Keypair.generate());
  await user.fundSol();
  return user;
}

// ---------------------------------------------------------------------------
// The vault under test.
// ---------------------------------------------------------------------------

export class VaultUnderTest {
  readonly vault: anchor.web3.PublicKey;
  readonly vaultSol: anchor.web3.PublicKey;
  readonly vaultCtoken: anchor.web3.PublicKey;
  treasury: anchor.web3.PublicKey = anchor.web3.PublicKey.default;

  constructor(
    private program: Program<Bower>,
    private provider: anchor.AnchorProvider,
    private payerKp: anchor.web3.Keypair,
    reserve: anchor.web3.PublicKey | string
  ) {
    const reserveKey = reserve instanceof anchor.web3.PublicKey ? reserve : new anchor.web3.PublicKey(reserve);
    this.vault = pda([Buffer.from("vault"), reserveKey.toBuffer()], program.programId);
    this.vaultSol = pda([Buffer.from("sol"), this.vault.toBuffer()], program.programId);
    this.vaultCtoken = pda([Buffer.from("ctoken"), this.vault.toBuffer()], program.programId);
  }

  positionOf(user: User) {
    return pda([Buffer.from("position"), this.vault.toBuffer(), user.publicKey], this.program.programId);
  }

  async sharesOf(user: User): Promise<BN> {
    return new BN((await this.program.account.position.fetch(this.positionOf(user))).shares.toString());
  }

  async totalShares(): Promise<BN> {
    return new BN((await this.program.account.vault.fetch(this.vault)).totalShares.toString());
  }

  /** kTokens (reserve collateral) currently held by the vault. */
  async kTokens(): Promise<bigint> {
    return tokenBalance(this.provider.connection, this.vaultCtoken);
  }

  private accounts(user: User, treasury?: anchor.web3.PublicKey, clock?: anchor.web3.PublicKey) {
    const t = treasury ?? this.treasury;
    return {
      vault: this.vault,
      solMint: pub(WSOL_MINT),
      vaultSol: this.vaultSol,
      vaultCtoken: this.vaultCtoken,
      kaminoProgram: pub(KLEND_PROGRAM),
      kaminoReserve: pub(SOL_RESERVE),
      kaminoMarket: pub(LENDING_MARKET),
      reserveCollateralMint: pub(RESERVE_COLLATERAL_MINT),
      reserveLiquiditySupply: pub(RESERVE_LIQUIDITY_SUPPLY),
      lendingMarketAuthority: pub(LENDING_MARKET_AUTHORITY),
      instructionSysvar: anchor.web3.SYSVAR_INSTRUCTIONS_PUBKEY,
      clock: clock ?? anchor.web3.SYSVAR_CLOCK_PUBKEY,
      lastRestartSysvar: new anchor.web3.PublicKey(
        "SysvarLastRestartS1ot1111111111111111111111"
      ),
      tokenProgram: TOKEN_PROGRAM_ID,
      treasury: t,
      systemProgram: anchor.web3.SystemProgram.programId,
    };
  }

  async initialize(deployer: User, opts: { withdrawFeeBps?: number; treasury: anchor.web3.PublicKey }) {
    this.treasury = opts.treasury;
    const ix = await this.program.methods
      .initialize(opts.withdrawFeeBps ?? 0)
      .accounts({
        ...this.accounts(deployer),
        payer: deployer.publicKey,
        reserveLiquidityMint: pub(WSOL_MINT),
        reserveCollateralMint: pub(RESERVE_COLLATERAL_MINT),
        kaminoReserve: pub(SOL_RESERVE),
        kaminoMarket: pub(LENDING_MARKET),
        kaminoProgram: pub(KLEND_PROGRAM),
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix), [], "initialize");
  }

  async depositIx(
    user: User,
    amount: BN,
    opts: {
      minSharesOut?: BN;
      rewardCfg?: anchor.web3.PublicKey;
      clock?: anchor.web3.PublicKey;
      /** Negative-path tests: override resolved instruction accounts. */
      overrides?: Record<string, anchor.web3.PublicKey>;
    } = {}
  ) {
    return this.program.methods
      .deposit(amount, opts.minSharesOut ?? new BN(0))
      .accounts({
        ...this.accounts(user, undefined, opts.clock),
        user: user.publicKey,
        position: this.positionOf(user),
        positionOwner: user.publicKey,
        userSol: user.solAta(),
        rewardCfg: opts.rewardCfg ?? null,
        ...(opts.overrides ?? {}),
      })
      .instruction();
  }

  async deposit(
    user: User,
    amount: BN,
    opts: {
      minSharesOut?: BN;
      rewardCfg?: anchor.web3.PublicKey;
      clock?: anchor.web3.PublicKey;
      /** Negative-path tests: override resolved instruction accounts. */
      overrides?: Record<string, anchor.web3.PublicKey>;
    } = {}
  ) {
    const signers = user.isPayer ? [] : [user.keypair];
    const ix = await this.depositIx(user, amount, opts);
    await sendTx(
      this.provider,
      new anchor.web3.Transaction()
        .add(anchor.web3.ComputeBudgetProgram.setComputeUnitLimit({ units: 600_000 }))
        .add(ix),
      signers,
      "deposit"
    );
  }

  async withdrawIx(
    user: User,
    shares: BN,
    opts: {
      minSolOut?: BN;
      rewardCfg?: anchor.web3.PublicKey;
      /** Negative-path tests: override resolved instruction accounts. */
      overrides?: Record<string, anchor.web3.PublicKey>;
    } = {}
  ) {
    return this.program.methods
      .withdraw(shares, opts.minSolOut ?? new BN(0))
      .accounts({
        ...this.accounts(user),
        user: user.publicKey,
        position: this.positionOf(user),
        positionOwner: user.publicKey,
        userSol: user.solAta(),
        rewardCfg: opts.rewardCfg ?? null,
        ...(opts.overrides ?? {}),
      })
      .instruction();
  }

  /** Move the fork to the slot where this position's withdrawal delay has
   *  elapsed. A withdraw inside that window, including the second
   *  transaction of a Jito bundle, stays locked. */
  private async settleWithdrawDelay(user: User) {
    const pos = await this.program.account.position.fetch(this.positionOf(user)).catch(() => null);
    if (!pos || pos.lastDepositSlot.isZero()) return;
    const readyAt = Number(pos.lastDepositSlot) + WITHDRAW_DELAY_SLOTS;
    const now = await clockSlot(this.provider.connection);
    if (now < readyAt) await timeTravelToSlot(this.provider.connection, readyAt);
  }

  async withdraw(
    user: User,
    shares: BN,
    opts: {
      minSolOut?: BN;
      rewardCfg?: anchor.web3.PublicKey;
      /** Negative-path tests: override resolved instruction accounts. */
      overrides?: Record<string, anchor.web3.PublicKey>;
    } = {}
  ) {
    const signers = user.isPayer ? [] : [user.keypair];
    await this.settleWithdrawDelay(user);
    const ix = await this.withdrawIx(user, shares, opts);
    await sendTx(
      this.provider,
      new anchor.web3.Transaction()
        .add(anchor.web3.ComputeBudgetProgram.setComputeUnitLimit({ units: 600_000 }))
        .add(ix),
      signers,
      "withdraw"
    );
  }

  async withdrawAll(user: User, opts: { minSolOut?: BN; rewardCfg?: anchor.web3.PublicKey } = {}) {
    await this.withdraw(user, await this.sharesOf(user), opts);
  }

  async setWithdrawFee(authority: User, feeBps: number) {
    const ix = await this.program.methods
      .setWithdrawFee(feeBps)
      .accounts({ authority: authority.publicKey, vault: this.vault })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async setPaused(authority: User, paused: boolean, signers: anchor.web3.Keypair[] = []) {
    const ix = await this.program.methods
      .pause(paused)
      .accounts({ authority: authority.publicKey, vault: this.vault })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix), signers);
  }

  async collectFees(authority: User) {
    const ix = await this.program.methods
      .collectFees()
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        vaultSol: this.vaultSol,
        treasury: this.treasury,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async sweepSurplus(authority: User, adminCtoken: anchor.web3.PublicKey) {
    const ix = await this.program.methods
      .sweepSurplus()
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        vaultSol: this.vaultSol,
        vaultCtoken: this.vaultCtoken,
        treasury: this.treasury,
        adminCtoken,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async setTreasury(authority: User, newTreasury: anchor.web3.PublicKey) {
    const ix = await this.program.methods
      .setTreasury()
      .accounts({ authority: authority.publicKey, vault: this.vault, newTreasury })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
    this.treasury = newTreasury;
  }

  async proposeAuthority(authority: User, newAuthority: anchor.web3.PublicKey) {
    const ix = await this.program.methods
      .proposeAuthority(newAuthority)
      .accounts({ authority: authority.publicKey, vault: this.vault })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async acceptAuthority(newAuthority: User) {
    const ix = await this.program.methods
      .acceptAuthority()
      .accounts({ authority: newAuthority.publicKey, vault: this.vault })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix), [newAuthority.keypair]);
  }

  /** Close an emptied position. Pass the reward pair only to forgive
   *  pending rewards that are unpayable (empty reward treasury). */
  async closePosition(
    user: User,
    opts: { rewardCfg?: anchor.web3.PublicKey; rewardTreasury?: anchor.web3.PublicKey } = {}
  ) {
    const ix = await this.program.methods
      .closePosition()
      .accounts({
        user: user.publicKey,
        vault: this.vault,
        position: this.positionOf(user),
        positionOwner: user.publicKey,
        rewardCfg: opts.rewardCfg ?? null,
        rewardTreasury: opts.rewardTreasury ?? null,
      })
      .instruction();
    await sendTx(
      this.provider,
      new anchor.web3.Transaction().add(ix),
      user.isPayer ? [] : [user.keypair]
    );
  }

  // ---- rewards ----

  rewardCfgFor(vault: anchor.web3.PublicKey, rewardMint: anchor.web3.PublicKey) {
    return pda([Buffer.from("reward"), vault.toBuffer(), rewardMint.toBuffer()], this.program.programId);
  }

  rewardTreasuryFor(vault: anchor.web3.PublicKey, rewardMint: anchor.web3.PublicKey) {
    return pda([Buffer.from("reward_treasury"), vault.toBuffer(), rewardMint.toBuffer()], this.program.programId);
  }

  async initializeReward(authority: User, rewardMint: anchor.web3.PublicKey, emissionsPerSlot: number, untilSlot: number) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const rewardTreasury = this.rewardTreasuryFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .initializeReward(new BN(emissionsPerSlot), new BN(untilSlot))
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        solMint: pub(WSOL_MINT),
        rewardMint,
        rewardCfg,
        rewardTreasury,
        clock: anchor.web3.SYSVAR_CLOCK_PUBKEY,
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: anchor.web3.SystemProgram.programId,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
    return { rewardCfg, rewardTreasury };
  }

  async setEmissions(authority: User, rewardMint: anchor.web3.PublicKey, emissionsPerSlot: number, untilSlot: number) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .setEmissions(new BN(emissionsPerSlot), new BN(untilSlot))
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        rewardCfg,
        rewardMint,
        clock: anchor.web3.SYSVAR_CLOCK_PUBKEY,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async fundRewards(funder: User, rewardMint: anchor.web3.PublicKey, amount: BN) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const rewardTreasury = this.rewardTreasuryFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .fundRewards(amount)
      .accounts({
        funder: funder.publicKey,
        vault: this.vault,
        rewardCfg,
        rewardMint,
        rewardTreasury,
        funderRewardAta: funder.rewardAta(rewardMint),
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  async claimRewards(user: User, rewardMint: anchor.web3.PublicKey) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const rewardTreasury = this.rewardTreasuryFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .claimRewards()
      .accounts({
        user: user.publicKey,
        vault: this.vault,
        position: this.positionOf(user),
        rewardMint,
        rewardCfg,
        rewardTreasury,
        userRewardAta: user.rewardAta(rewardMint),
        clock: anchor.web3.SYSVAR_CLOCK_PUBKEY,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix), user.isPayer ? [] : [user.keypair]);
  }

  async recoverRewards(authority: User, rewardMint: anchor.web3.PublicKey) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const rewardTreasury = this.rewardTreasuryFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .recoverRewards()
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        rewardMint,
        rewardCfg,
        rewardTreasury,
        adminRewardAta: authority.rewardAta(rewardMint),
        clock: anchor.web3.SYSVAR_CLOCK_PUBKEY,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix));
  }

  // ---- direct reward operations (ship disabled; authority switch) ----

  async setRewardOpsDisabled(authority: User, disabled: boolean) {
    const ix = await this.program.methods
      .setRewardOpsDisabled(disabled)
      .accounts({ authority: authority.publicKey, vault: this.vault })
      .instruction();
    await sendTx(this.provider, new anchor.web3.Transaction().add(ix), authority.isPayer ? [] : [authority.keypair]);
  }

  /** Mint reward tokens straight into the reward treasury (signer must be
   *  the reward mint's mint authority; vault must have the ops enabled). */
  async addRewards(mintAuthority: User, rewardMint: anchor.web3.PublicKey, amount: BN) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const rewardTreasury = this.rewardTreasuryFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .addRewards(amount)
      .accounts({
        mintAuthority: mintAuthority.publicKey,
        vault: this.vault,
        rewardMint,
        rewardCfg,
        rewardTreasury,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();
    await sendTx(
      this.provider,
      new anchor.web3.Transaction().add(ix),
      mintAuthority.isPayer ? [] : [mintAuthority.keypair]
    );
  }

  /** Grant `amount` claimable pending rewards on a user's position (vault
   *  authority only; vault must have the ops enabled). */
  async grantRewards(authority: User, user: User, rewardMint: anchor.web3.PublicKey, amount: BN) {
    const rewardCfg = this.rewardCfgFor(this.vault, rewardMint);
    const ix = await this.program.methods
      .grantRewards(amount)
      .accounts({
        authority: authority.publicKey,
        vault: this.vault,
        user: user.publicKey,
        rewardMint,
        rewardCfg,
        position: this.positionOf(user),
        clock: anchor.web3.SYSVAR_CLOCK_PUBKEY,
      })
      .instruction();
    await sendTx(
      this.provider,
      new anchor.web3.Transaction().add(ix),
      authority.isPayer ? [] : [authority.keypair]
    );
  }
}

function pub(k: string) {
  return new anchor.web3.PublicKey(k);
}
