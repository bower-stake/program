#!/usr/bin/env bash
# The one test pipeline: REAL Kamino KLend on a surfpool mainnet fork.
#
# Two modes:
#   fixed fixtures (default)  — preload tests/fixture-snapshot.json; the fork
#                               needs NO mainnet access at test time. Fast
#                               and deterministic.
#   new download (--fresh)    — clone everything fresh from mainnet, then
#                               re-export the snapshot for future default runs.
#
#   anchor test              # fixed fixtures (falls back to a fresh download
#                            # if no snapshot exists yet)
#   anchor test -- --fresh   # force a fresh mainnet download
#
# Both modes: deploy via `surfnet_writeProgram`, mock tester wSOL balances
# via `surfnet_setAccount`, run tests/bower.ts.
#
# Env: RPC_URL (datasource), NO_SNAPSHOT=1 (same as --fresh), FRESH=1.
# Flags:
#   --no-build   skip `anchor build` + IDL copy. REQUIRED when invoked as the
#                Anchor.toml `test` script: the parent `anchor test` already
#                built the program, and a nested `anchor build` deadlocks on
#                the platform-tools lock the parent anchor process holds
#                (it waits forever at "== building ==").
#   --port N     RPC port for OUR surfpool (default 8899). REQUIRED under
#                `anchor test`: anchor 1.2+ auto-starts its own surfpool on
#                8899, which would collide with ours.
set -uo pipefail
cd "$(dirname "$0")/.."

PORT=8899
NO_BUILD=
while [ $# -gt 0 ]; do
  case "$1" in
    --fresh) FRESH=1;;
    --no-build) NO_BUILD=1;;
    --port) PORT="$2"; shift;;
    --port=*) PORT="${1#--port=}";;
  esac
  shift
done

# Datasource for lazy account cloning. api.mainnet-beta is the stable
# default: publicnode rate-limits the burst of getAccountInfo requests the
# first hooked-up transaction fires, killing the suite's before-all hook
# with "Failed to fetch accounts from remote". Override with RPC_URL=.
RPC_URL=${RPC_URL:-"https://api.mainnet-beta.solana.com"}
RPC="http://127.0.0.1:$PORT"
# web3.js derives its confirmation websocket as RPC port + 1. Keeping this
# fixed at 8898 made standalone port 8899 (and every custom port) time out.
WS_PORT=$((PORT + 1))
STUDIO_PORT=${STUDIO_PORT:-18498}
SNAPSHOT=tests/fixture-snapshot.json
# Local overlay of the snapshot with explicit "closed" (0-lamport) overrides
# for the program-owned accounts that now REALLY exist on mainnet — since the
# program went live, the fork would otherwise lazily clone the production
# vault (old layout!) plus its token accounts in, and then every suite-side
# `initialize` would fail "account already in use" (Allocate) forever.
SNAPSHOT_LOCAL="${SNAPSHOT}.local"
SURFPOOL=${SURFPOOL:-$HOME/.local/bin/surfpool}
FRESH=${FRESH:-}
ADMIN_KEY=keys/admin.json
ADMIN_PK=$(solana-keygen pubkey "$ADMIN_KEY" 2>/dev/null || true)

cleanup() {
  # Only kill OUR surfpool (identified by the --port flag). Under `anchor
  # test` the parent anchor process runs its own surfpool on 8899 — killing
  # it would disrupt the harness.
  pkill -9 -f "[s]urfpool start.*--port $PORT" 2>/dev/null || true
}
trap cleanup EXIT

deploy() {
  python3 - "$RPC" <<'PYEOF'
import json, sys, urllib.request
rpc = sys.argv[1]
so = open("target/deploy/bower.so", "rb").read()
# Target = the program id the BUILT CODE DECLARES (target/idl is generated from
# lib.rs `declare_id!` by the same `anchor build` that produced the .so). The
# fork lazily clones whatever binary mainnet has at that address — surfnet
# _writeProgram overwrites it with the FRESH build, which is the whole point
# of running the suite after a source change.
program_id = json.load(open("target/idl/bower.json"))["address"]
body = {"jsonrpc": "2.0", "id": 1, "method": "surfnet_writeProgram",
        "params": [program_id, so.hex(), 0]}
req = urllib.request.Request(rpc, json.dumps(body).encode(), {"Content-Type": "application/json"})
print(urllib.request.urlopen(req, timeout=180).read().decode()[:200])
PYEOF
}

# Overlay the fixture snapshot with explicit 0-lamport ("nonexistent")
# overrides for the program-owned accounts that REALLY exist on mainnet
# since the deploy: without this, the fork lazily clones the production
# vault (old, pre-audit layout) plus its wSOL/kToken accounts into the SVM on
# first touch, and the suite-side `initialize` then dies forever on
# "Allocate: account already in use". Suppressed: vault, vault_sol,
# vault_ctoken, and the admin's own position PDA (the suite payer/authority
# is keys/admin.json; if the admin ever self-deposits on mainnet, its
# confirmed-shares PDA must not leak into suite assertions either).
#
# A preloaded snapshot entry BEATS the remote lazy clone — verified
# experimentally: getAccountInfo on the overridden vault answers null
# instead of re-materializing the mainnet account.
patch_snapshot() {
  [ -f target/idl/bower.json ] || { echo "no built IDL — run without --no-build first" >&2; exit 1; }
  local pid
  pid=$(python3 -c 'import json; print(json.load(open("target/idl/bower.json"))["address"])')
  [ -n "$ADMIN_PK" ] || { echo "keys/admin.json (the suite payer / vault authority) is missing" >&2; exit 1; }
  node - "$pid" "$ADMIN_PK" "$SNAPSHOT" "$SNAPSHOT_LOCAL" <<'NODEEOF' || exit 1
const fs = require("fs");
const web3 = require("@solana/web3.js");
const [pidArg, adminArg, snapPath, outPath] = process.argv.slice(2);
const pid = new web3.PublicKey(pidArg);
const RESERVE = new web3.PublicKey("d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q"); // tests/helpers SOL_RESERVE
const pda = (...seeds) =>
  web3.PublicKey.findProgramAddressSync(seeds.map((s) => (s instanceof web3.PublicKey ? s.toBuffer() : s)), pid)[0];
const vault = pda("vault", RESERVE);
const suppressed = [
  vault,
  pda("sol", vault),
  pda("ctoken", vault),
  pda("position", vault, new web3.PublicKey(adminArg)),
];
// Textual surgery, NOT a JSON round-trip: JS numbers cannot hold the u64
// lamports the raw file carries (e.g. 18446744073709551615), and re-stringify
// would corrupt them into floats the loader rejects.
let raw = fs.readFileSync(snapPath, "utf8").trim();
const marker = (k) =>
  `,"${k}":{"lamports":0,"data":"","owner":"11111111111111111111111111111111","executable":false,"rentEpoch":0}`;
raw = raw.slice(0, -1) + suppressed.map(marker).join("") + "}";
fs.writeFileSync(outPath, raw);
console.log("  snapshot overlay:", outPath);
console.log("    suppressed (forced nonexistent):", suppressed.map((k) => k.toBase58()).join(", "));
NODEEOF
}

run_suite() {
  ANCHOR_PROVIDER_URL="$RPC" \
  yarn run ts-mocha -p ./tsconfig.json --timeout 600000 tests/bower.ts
}

# Accounts that MUST exist on mainnet and get pre-warmed. NOTE: the lending
# market authority is intentionally absent — it is a PDA with no account on
# mainnet (KLend derives and validates it without reading data), so waiting
# for it would hang forever.
FIXTURE_SCRIPT='import json, sys, time, urllib.request
rpc, snap_path = sys.argv[1], sys.argv[2]
FIXTURE = [
    "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD",   # KLend program
    "So11111111111111111111111111111111111111112",   # wSOL mint
    "7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF",   # lending market (main SOL/BTC market)
    "d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q",   # SOL reserve (biggest SOL pool)
    "GafNuUXj9rxGLn4y79dPu6MHSuPWeJR6UtTWuexpGh3U",   # liquidity supply vault
    "2UywZrUdyqs5vDchy7fKQJKau2RVyuzBev2XKGPDSiX1",   # kToken mint
    "8NXMyRD91p3nof61BTkJvrfpGTASHygz1cUvc3HvwyGS",   # collateral supply vault
]
import os
os.makedirs(os.path.dirname(snap_path) or ".", exist_ok=True)
def call(method, params, timeout=60):
    req = urllib.request.Request(rpc, json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode(), {"Content-Type": "application/json"})
    return json.load(urllib.request.urlopen(req, timeout=timeout))
deadline = time.time() + 240
while time.time() < deadline:
    try:
        r = call("getMultipleAccounts", [FIXTURE, {"encoding": "base64"}])
        vals = r["result"]["value"]
        missing = [k for k, v in zip(FIXTURE, vals) if v is None]
        if not missing:
            print("all fixture accounts cloned")
            snap = call("surfnet_exportSnapshot", []).get("result", {})
            with open(snap_path, "w") as f:
                json.dump(snap.get("value", snap), f)
            print("snapshot exported to", snap_path)
            sys.exit(0)
        print("waiting for %d accounts: %s" % (len(missing), ", ".join(k[:8] for k in missing)))
    except Exception as e:
        print("warm-up retry: %s" % e)
    time.sleep(3)
sys.exit("fixture cache never fully warmed")'

echo "== building =="
if [ -n "$NO_BUILD" ]; then
  # Parent `anchor test` already built program + IDL. Just sync the IDL.
  [ -f target/idl/bower.json ] || { echo "no built IDL — run without --no-build" >&2; exit 1; }
  mkdir -p idl && cp target/idl/bower.json idl/ || exit $?
else
  anchor build || exit $?
  mkdir -p idl && cp target/idl/bower.json idl/ || exit $?
fi
USE_SNAPSHOT=()
MODE="fixed fixtures (snapshot preload)"
if [ -n "$FRESH" ] || [ -n "${NO_SNAPSHOT:-}" ]; then
  MODE="fresh mainnet download"
  rm -f "$SNAPSHOT"
elif [ ! -f "$SNAPSHOT" ]; then
  MODE="first run: fresh download, then the snapshot is saved"
else
  patch_snapshot
  USE_SNAPSHOT=(--snapshot "$SNAPSHOT_LOCAL")
fi

echo "== mode: $MODE =="

RESULT=1
for ATTEMPT in 1 2 3; do
  echo "== attempt $ATTEMPT: starting surfpool (datasource: $RPC_URL) =="

  # A fresh download needs a healthy datasource before surfpool starts
  # (surfpool gives up if its first datasource probe fails).
  if [ -n "$FRESH" ] || [ ! -f "$SNAPSHOT" ]; then
    for i in $(seq 1 60); do
      curl -s --max-time 5 -X POST "$RPC_URL" -H 'Content-Type: application/json' \
           -d '{"jsonrpc":"2.0","id":1,"method":"getSlot"}' 2>/dev/null | grep -q result && break
      sleep 2
    done
  fi

  cleanup
  # --surfnet-id isolates our state from any other surfpool instance (anchor
  # test spawns its own surfpool with the default id — sharing it corrupts
  # both forks).
  # -a funds keys/admin.json: the suite payer must BE the on-chain ALLOWED
  # _INITIALIZER (initialize rejects anyone else), and the authority that
  # admin instructions sign as. The default id.json airdrop stays.
  # Redirect surfpool's (very chatty) output to a file: when the test script
  # runs under `anchor test`, anchor-cli pipes our stdout and doesn't drain
  # it fast enough — surfpool blocks on a full pipe and never finishes
  # loading the snapshot.
  "$SURFPOOL" start --rpc-url "$RPC_URL" -a "$ADMIN_PK" --no-studio --no-tui --port "$PORT" --ws-port "$WS_PORT" --studio-port "$STUDIO_PORT" --surfnet-id bower --yes --no-deploy "${USE_SNAPSHOT[@]}" > /tmp/surfpool-test.log 2>&1 &
  UP=0
  for i in $(seq 1 30); do
    sleep 2
    if curl -s --max-time 5 -X POST "$RPC" -H 'Content-Type: application/json' \
         -d '{"jsonrpc":"2.0","id":1,"method":"getHealth"}' 2>/dev/null | grep -q result; then
      echo "fork RPC is up"
      UP=1
      break
    fi
  done
  [ "$UP" = "1" ] || continue

  if [ ! -f "$SNAPSHOT" ]; then
    echo "== warming the fixture cache (first run) =="
    if python3 - "$RPC" "$SNAPSHOT" <<<"$FIXTURE_SCRIPT"; then
      # Snapshot saved: restart the fork preloaded with the OVERLAID variant
      # (mainnet-colliding vault accounts forced nonexistent) so the suite
      # runs from the same starting state as every future default run.
      echo "== overlaying the exported snapshot =="
      patch_snapshot
      echo "== restarting fork with the snapshot preloaded =="
      USE_SNAPSHOT=(--snapshot "$SNAPSHOT_LOCAL")
      cleanup
      "$SURFPOOL" start --rpc-url "$RPC_URL" -a "$ADMIN_PK" --no-studio --no-tui --port "$PORT" --ws-port "$WS_PORT" --studio-port "$STUDIO_PORT" --surfnet-id bower --yes --no-deploy "${USE_SNAPSHOT[@]}" > /tmp/surfpool-test.log 2>&1 &
      for i in $(seq 1 30); do
        sleep 2
        curl -s --max-time 5 -X POST "$RPC" -H 'Content-Type: application/json' \
             -d '{"jsonrpc":"2.0","id":1,"method":"getHealth"}' 2>/dev/null | grep -q result && break
      done
    else
      echo "warm-up failed; retrying attempt"
      continue
    fi
  fi

  echo "== deploying the vault (surfnet_writeProgram) =="
  deploy || continue

  echo "== running the suite =="
  if run_suite; then
    RESULT=0
    break
  else
    RESULT=$?
    echo "== suite failed (exit $RESULT), retrying on a fresh fork =="
    sleep 10
  fi
done

exit "$RESULT"
