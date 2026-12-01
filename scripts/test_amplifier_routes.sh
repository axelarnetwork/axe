#!/usr/bin/env bash
# scripts/test_amplifier_routes.sh
#
# Smoke-test every wired axe route for a given (network, protocol) in parallel,
# then print a tick/cross summary. The same script is invoked by the GitHub
# Actions workflow (.github/workflows/test-amplifier-routes.yml) and locally
# from the developer's terminal.
#
# Usage:
#   NETWORK=testnet PROTOCOL=its ./scripts/test_amplifier_routes.sh
#
# Required env vars:
#   NETWORK     mainnet | testnet | stagenet | devnet-amplifier
#   PROTOCOL    gmp | its
#
# Optional env vars:
#   NUM_TXS     transactions per route (default: 1)
#   AXE_BIN     path to axe binary or name on PATH (default: "axe")
#   CONFIG_DIR  directory holding <network>.json chains-config files
#               (default: ../axelar-contract-deployments/axelar-chains-config/info)
#   RESULTS_DIR where per-route logs land (default: mktemp -d)
#
# Exit status:
#   0  every route succeeded
#   1  at least one route failed (skipped routes don't count as failures)

set -euo pipefail

# ---------------------------------------------------------------------------
# Inputs + preflight
# ---------------------------------------------------------------------------

: "${NETWORK:?NETWORK env var required (mainnet|testnet|stagenet|devnet-amplifier)}"
: "${PROTOCOL:?PROTOCOL env var required (gmp|its)}"

NUM_TXS="${NUM_TXS:-1}"
AXE_BIN="${AXE_BIN:-axe}"
CONFIG_DIR="${CONFIG_DIR:-../axelar-contract-deployments/axelar-chains-config/info}"

case "$NETWORK" in
    mainnet|testnet|stagenet|devnet-amplifier) ;;
    *) echo "::error::Invalid NETWORK: $NETWORK" >&2; exit 1 ;;
esac
case "$PROTOCOL" in
    gmp|its|its-with-data) ;;
    *) echo "::error::Invalid PROTOCOL: $PROTOCOL" >&2; exit 1 ;;
esac

CONFIG_PATH="$CONFIG_DIR/$NETWORK.json"
if [ ! -f "$CONFIG_PATH" ]; then
    echo "::error::Chains config not found at $CONFIG_PATH" >&2
    exit 1
fi

if ! command -v "$AXE_BIN" >/dev/null 2>&1 && [ ! -x "$AXE_BIN" ]; then
    echo "::error::axe binary not found: $AXE_BIN (set AXE_BIN env or add axe to PATH)" >&2
    exit 1
fi

if ! command -v jq >/dev/null 2>&1; then
    echo "::error::jq is required for this script" >&2
    exit 1
fi

RESULTS_DIR="${RESULTS_DIR:-$(mktemp -d -t axe-amplifier-routes.XXXXXX)}"
mkdir -p "$RESULTS_DIR"

# ---------------------------------------------------------------------------
# Embedded mappings — keep in sync with .github/actions/run-loadtest/action.yml
# ---------------------------------------------------------------------------

# display name -> per-network axelar ID
CHAIN_MAP=$(cat <<'EOF'
{
  "Arbitrum":    {"mainnet": "arbitrum",   "testnet": "arbitrum-sepolia", "stagenet": "arbitrum-sepolia"},
  "Arc":         {"mainnet": "arc", "testnet": "arc-8", "devnet-amplifier": "arc-2"},
  "Avalanche":   {"mainnet": "avalanche",  "testnet": "avalanche",        "stagenet": "avalanche",  "devnet-amplifier": "avalanche-fuji"},
  "Base":        {"mainnet": "base",       "testnet": "base-sepolia",     "stagenet": "base-sepolia"},
  "Ethereum":    {"mainnet": "ethereum",   "testnet": "ethereum-sepolia", "stagenet": "ethereum-sepolia"},
  "Hedera":      {"mainnet": "hedera",   "testnet": "hedera"},
  "Hyperliquid": {"mainnet": "hyperliquid","testnet": "hyperliquid",      "stagenet": "hyperliquid"},
  "Monad":       {"mainnet": "monad",      "testnet": "monad-3",          "stagenet": "monad"},
  "Optimism":    {"mainnet": "optimism",   "testnet": "optimism-sepolia", "stagenet": "optimism-sepolia"},
  "Robinhood":   {"mainnet": "robinhood", "testnet": "robinhood"},
  "Solana":      {"mainnet": "solana",     "testnet": "solana",           "stagenet": "solana-stagenet-3", "devnet-amplifier": "solana-18"},
  "Stellar":     {"mainnet": "stellar",    "testnet": "stellar-2026-q1-2"},
  "Sui":         {"mainnet": "sui",        "testnet": "sui",              "stagenet": "sui", "devnet-amplifier": "sui-2"},
  "XRPL":        {"mainnet": "xrpl",       "testnet": "xrpl",             "stagenet": "xrpl", "devnet-amplifier": "xrpl-dev"},
  "XRPL EVM":    {"mainnet": "xrpl-evm",   "testnet": "xrpl-evm",         "stagenet": "xrpl-evm"}
}
EOF
)

# display name -> axe-side chain type bucket (drives the route check)
CHAIN_TYPES=$(cat <<'EOF'
{
  "Arbitrum":    "evm",
  "Arc":         "evm",
  "Avalanche":   "evm",
  "Base":        "evm",
  "Ethereum":    "evm",
  "Hedera":      "evm",
  "Hyperliquid": "evm",
  "Monad":       "evm",
  "Optimism":    "evm",
  "Robinhood":   "evm",
  "Solana":      "sol",
  "Stellar":     "stellar",
  "Sui":         "sui",
  "XRPL":        "xrpl",
  "XRPL EVM":    "evm"
}
EOF
)

# Mirrors the dispatcher in src/commands/load_test/mod.rs:218.
ROUTES_MAP=$(cat <<'EOF'
{
  "gmp": {
    "evm":     ["evm", "sol", "sui", "stellar"],
    "sol":     ["evm", "sol", "sui", "stellar"],
    "stellar": ["evm", "sol", "sui"],
    "sui":     ["evm"]
  },
  "its": {
    "evm":     ["evm", "sol", "stellar", "sui", "xrpl"],
    "sol":     ["evm", "sui"],
    "stellar": ["evm", "sol", "sui"],
    "sui":     ["evm"],
    "xrpl":    ["evm"]
  },
  "its-with-data": {
    "evm": ["sol"]
  }
}
EOF
)

# ---------------------------------------------------------------------------
# Per-(NETWORK, PROTOCOL) route fleet
# ---------------------------------------------------------------------------

# Fleet design philosophy:
#   * Strict coverage: every chain appears exactly 1× as source and 1× as
#     destination. No chain doubled.
#   * ITS uses three pairs; Sui is omitted because axe Sui-source ITS needs
#     a pre-registered AXE token (mod.rs:323-326) and Sui-as-ITS-dst is
#     unwired in the dispatcher.
#   * GMP uses one pair (Stellar↔Solana) plus a 3-cycle
#     (Sui→Hyperliquid→Hedera→Sui). The 3-cycle absorbs the odd-count
#     Sui without doubling, exploiting that sui→evm, evm→evm, and evm→sui
#     GMP are all wired.
#   * The dispatch loop below groups routes by source chain and serializes
#     within each group so same-wallet nonce races don't happen.
case "$NETWORK/$PROTOCOL" in
    testnet/its)
        # Mirrors MATRIX_TESTNET_ITS in the workflow. XRPL↔XRPL EVM uses the
        # canonical XRP token; every other ITS pair (Monad-3↔Hedera,
        # Hyperliquid↔Solana, Avalanche↔Monad-3, Avalanche→Ethereum) uses the
        # single canonical testnet AXE v3, tokenId 0x7ad51200 (home avalanche,
        # deployer = the workflow wallet). All verified end-to-end. Stellar
        # removed during the testnet Stellar executor outage; Sui omitted (no
        # testnet gas to source from it).
        FLEET=$(cat <<'EOF'
[
  {"name":"XRPL -> XRPL EVM","src":"XRPL","dst":"XRPL EVM"},
  {"name":"XRPL EVM -> XRPL","src":"XRPL EVM","dst":"XRPL"},
  {"name":"Monad -> Hedera","src":"Monad","dst":"Hedera"},
  {"name":"Hedera -> Monad","src":"Hedera","dst":"Monad"},
  {"name":"Hyperliquid -> Solana","src":"Hyperliquid","dst":"Solana"},
  {"name":"Solana -> Hyperliquid","src":"Solana","dst":"Hyperliquid"},
  {"name":"Arc -> Robinhood","src":"Arc","dst":"Robinhood"},
  {"name":"Robinhood -> Arc","src":"Robinhood","dst":"Arc"}
]
EOF
)
        ;;
    testnet/gmp)
        # Stellar → Solana → Sui → Hyperliquid → Stellar 4-cycle.
        # Strict 1×src + 1×dst per chain. Every leg wired in axe; adds the
        # Sol↔Sui edge coverage now that gmp::run_sui_to_sol is implemented.
        #
        # TODO(hedera): when the Hedera ITS deploy blocker is fixed upstream
        # add Hedera back via a 5-cycle (Stellar→Sol→Sui→HL→Hedera→Stellar).
        FLEET=$(cat <<'EOF'
[
  {"name":"Stellar -> Solana","src":"Stellar","dst":"Solana"},
  {"name":"Solana -> Sui","src":"Solana","dst":"Sui"},
  {"name":"Sui -> Hyperliquid","src":"Sui","dst":"Hyperliquid"},
  {"name":"Hyperliquid -> Stellar","src":"Hyperliquid","dst":"Stellar"}
]
EOF
)
        ;;
    mainnet/its)
        # Solana -> Robinhood -> Arc -> Solana is a 3-cycle on the canonical
        # AXE v3, so each of the three wallets is refilled by the leg before
        # it. All six trust directions between the three chains are set.
        # Mainnet ITS fleet — mirrors MATRIX_MAINNET_ITS in
        # .github/workflows/test-amplifier-routes.yml. Four pairs picked so
        # each of the 8 chains is exercised as both source and destination
        # exactly once: XRPL↔XRPL EVM, HL↔Stellar, Sui↔Solana, Monad↔Hedera.
        # Hedera-EVM-side AXE is HTS-fork; Sui-side AXE was auto-deployed
        # by ITS during receive_deploy_interchain_token (TreasuryCap
        # retained by ITS); supply on Hedera/Monad/Sui seeded by xrpl-evm
        # interchainTransfers.
        FLEET=$(cat <<'EOF'
[
  {"name":"Arc -> Solana","src":"Arc","dst":"Solana"},
  {"name":"Solana -> Robinhood","src":"Solana","dst":"Robinhood"},
  {"name":"Robinhood -> Arc","src":"Robinhood","dst":"Arc"},
  {"name":"XRPL -> XRPL EVM","src":"XRPL","dst":"XRPL EVM"},
  {"name":"XRPL EVM -> XRPL","src":"XRPL EVM","dst":"XRPL"},
  {"name":"Hyperliquid -> Stellar","src":"Hyperliquid","dst":"Stellar"},
  {"name":"Stellar -> Hyperliquid","src":"Stellar","dst":"Hyperliquid"},
  {"name":"Sui -> Solana","src":"Sui","dst":"Solana"},
  {"name":"Solana -> Sui","src":"Solana","dst":"Sui"},
  {"name":"Monad -> Hedera","src":"Monad","dst":"Hedera"},
  {"name":"Hedera -> Monad","src":"Hedera","dst":"Monad"}
]
EOF
)
        ;;
    mainnet/gmp)
        # Mainnet GMP fleet — mirrors MATRIX_MAINNET_GMP in
        # .github/workflows/test-amplifier-routes.yml. Stellar → Solana →
        # Sui → Hyperliquid → Stellar 4-cycle (strict 1×src + 1×dst).
        FLEET=$(cat <<'EOF'
[
  {"name":"Stellar -> Solana","src":"Stellar","dst":"Solana"},
  {"name":"Solana -> Sui","src":"Solana","dst":"Sui"},
  {"name":"Sui -> Hyperliquid","src":"Sui","dst":"Hyperliquid"},
  {"name":"Hyperliquid -> Stellar","src":"Hyperliquid","dst":"Stellar"}
]
EOF
)
        ;;
    *)
        echo "::error::No route fleet defined for $NETWORK/$PROTOCOL yet — extend the case block in $0" >&2
        exit 1
        ;;
esac

# ---------------------------------------------------------------------------
# Per-route runner (background-able)
# ---------------------------------------------------------------------------

# Pipe-delimited status format: "<display name>|<status>|<detail>".
# Status is one of: success, failure, skipped.
run_route() {
    local idx="$1" name="$2" src_display="$3" dst_display="$4"
    local logfile="$RESULTS_DIR/$idx.log"
    local statusfile="$RESULTS_DIR/$idx.status"

    # Resolve display name -> network-specific axelar ID
    local src_id dst_id
    src_id=$(echo "$CHAIN_MAP" | jq -r --arg n "$src_display" --arg net "$NETWORK" '.[$n][$net] // empty')
    dst_id=$(echo "$CHAIN_MAP" | jq -r --arg n "$dst_display" --arg net "$NETWORK" '.[$n][$net] // empty')
    if [ -z "$src_id" ] || [ -z "$dst_id" ]; then
        printf '%s|skipped|chain not configured on %s\n' "$name" "$NETWORK" > "$statusfile"
        return
    fi

    # Cross-check against the dispatcher's supported route matrix
    local src_type dst_type allowed
    src_type=$(echo "$CHAIN_TYPES" | jq -r --arg c "$src_display" '.[$c] // empty')
    dst_type=$(echo "$CHAIN_TYPES" | jq -r --arg c "$dst_display" '.[$c] // empty')
    allowed=$(echo "$ROUTES_MAP" | jq -r --arg p "$PROTOCOL" --arg s "$src_type" \
                                       --arg d "$dst_type" '.[$p][$s] // [] | index($d)')
    if [ "$allowed" = "null" ]; then
        printf '%s|skipped|%s route not wired in dispatcher (%s -> %s)\n' \
            "$name" "$PROTOCOL" "$src_type" "$dst_type" > "$statusfile"
        return
    fi

    # Run axe — capture stdout+stderr to per-route log
    local start_ts elapsed exit_code
    start_ts=$(date +%s)
    set +e
    "$AXE_BIN" test load-test \
        --config "$CONFIG_PATH" \
        --source-chain "$src_id" \
        --destination-chain "$dst_id" \
        --protocol "$PROTOCOL" \
        --num-txs "$NUM_TXS" \
        > "$logfile" 2>&1
    exit_code=$?
    set -e
    elapsed=$(( $(date +%s) - start_ts ))

    if [ "$exit_code" -eq 0 ]; then
        printf '%s|success|%ds\n' "$name" "$elapsed" > "$statusfile"
    else
        printf '%s|failure|%ds (exit %d)\n' "$name" "$elapsed" "$exit_code" > "$statusfile"
    fi
}

# ---------------------------------------------------------------------------
# Fan out + wait
# ---------------------------------------------------------------------------

echo "Amplifier route fleet — $NETWORK / $PROTOCOL"
echo "axe binary:  $AXE_BIN"
echo "config:      $CONFIG_PATH"
echo "results dir: $RESULTS_DIR"
echo ""

# Routes are grouped by source chain. Routes within a group run sequentially
# (so they don't race on the source wallet's nonce — axe deploys a fresh
# AXE/SenderReceiver from the source chain's main wallet on first run, and
# two concurrent deploys from the same wallet collide). Groups run in
# parallel across distinct source chains.
declare -A SRC_GROUPS
declare -a NAMES SRCS DSTS
i=0
while IFS= read -r route_json; do
    NAMES[$i]=$(echo "$route_json" | jq -r '.name')
    SRCS[$i]=$( echo "$route_json" | jq -r '.src')
    DSTS[$i]=$( echo "$route_json" | jq -r '.dst')
    SRC_GROUPS[${SRCS[$i]}]+="$i "
    i=$((i + 1))
done < <(echo "$FLEET" | jq -c '.[]')
TOTAL=$i

echo "Dispatching $TOTAL routes in ${#SRC_GROUPS[@]} source-chain groups"
echo "(groups run in parallel; routes within a group run sequentially):"
# Loop with `while IFS= read -r` (not `for src in $(...)`) so source chain
# names containing spaces (e.g. "XRPL EVM") aren't word-split.
while IFS= read -r src; do
    indices="${SRC_GROUPS[$src]}"
    # shellcheck disable=SC2086
    count=$(echo $indices | wc -w)
    echo "  [$src] $count route(s):"
    for idx in $indices; do
        echo "    -> ${NAMES[$idx]}"
    done
done < <(printf '%s\n' "${!SRC_GROUPS[@]}" | sort)
echo ""

PIDS=()
while IFS= read -r src; do
    indices="${SRC_GROUPS[$src]}"
    (
        # shellcheck disable=SC2086
        for idx in $indices; do
            run_route "$idx" "${NAMES[$idx]}" "${SRCS[$idx]}" "${DSTS[$idx]}"
        done
    ) &
    PIDS+=($!)
done < <(printf '%s\n' "${!SRC_GROUPS[@]}")

echo "${#PIDS[@]} groups started (pids: ${PIDS[*]}). Waiting..."
echo ""

# Wait for all background group runners. `wait` returns the exit code of the
# last one; we don't care — per-route exit code lives in the status file.
wait || true

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------

echo "==============================================="
echo "  Amplifier route fleet — $NETWORK / $PROTOCOL"
echo "==============================================="
passed=0; failed=0; skipped=0
for ((idx = 0; idx < TOTAL; idx++)); do
    statusfile="$RESULTS_DIR/$idx.status"
    if [ ! -f "$statusfile" ]; then
        echo "  ?  (no status file for route #$idx)"
        failed=$((failed + 1))
        continue
    fi
    IFS='|' read -r name status detail < "$statusfile"
    case "$status" in
        success)
            printf '  ✓  %-24s (%s)\n' "$name" "$detail"
            passed=$((passed + 1)) ;;
        failure)
            printf '  ✗  %-24s (%s)\n' "$name" "$detail"
            failed=$((failed + 1)) ;;
        skipped)
            printf '  -  %-24s (%s)\n' "$name" "$detail"
            skipped=$((skipped + 1)) ;;
        *)
            printf '  ?  %-24s (unknown status: %s)\n' "$name" "$status"
            failed=$((failed + 1)) ;;
    esac
done
echo "-----------------------------------------------"
printf '  %d passed, %d failed, %d skipped (out of %d)\n' \
    "$passed" "$failed" "$skipped" "$TOTAL"
echo ""
echo "Per-route logs: $RESULTS_DIR/<idx>.log"

[ "$failed" -eq 0 ] || exit 1
