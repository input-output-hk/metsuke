#!/usr/bin/env bash
#
# Re-record the PrometheusSimple cassette fixtures under
# crates/metsuke/tests/fixtures/recordings/ from a relay on the public Leios
# testnet, in the two node states whose metric sets differ. When to run and
# what to commit with the output: crates/metsuke/tests/fixtures/README.md.
#
# A relay against a real chain with real peers is the point: a metric absent
# from one of these bodies is evidence the node did not emit it, not an
# artefact of a devnet that structurally cannot reach the state.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
recordings="$repo/crates/metsuke/tests/fixtures/recordings"

# How far the first run syncs before it is restarted. The replay body only
# exists while the node is rebuilding its ledger from a snapshot older than
# its chain, so the wider that gap the wider the window to scrape it in.
#
# A maximum rather than a target, and it cannot be derived: the endpoint says
# where the node has reached, never where the chain ends, and this script
# builds no cardano-cli to ask. So it is set low enough for a network respun
# some days ago, and a respin younger than this many blocks stops the run
# below with the height to use instead.
SYNC_BLOCKS="${SYNC_BLOCKS:-8000}"
PORT="${PORT:-3010}"
# Keep an existing node on this host out of the recording.
METRICS_PORT="${METRICS_PORT:-12798}"
metrics_url="http://127.0.0.1:$METRICS_PORT/metrics"

need() {
  for cmd in "$@"; do
    command -v "$cmd" >/dev/null || {
      echo "error: $cmd not found on PATH" >&2
      exit 1
    }
  done
}
need nix jq curl
if curl -s -m 3 "$metrics_url" >/dev/null; then
  echo "error: $metrics_url already answers; set METRICS_PORT to an unused port" >&2
  exit 1
fi

# The Leios source pinned in flake.nix, and the patched cardano-node rev its
# own lock file pins, the same binary the testnet relay package runs.
leios_rev=$(jq -r '.nodes."cardano-node-leios".locked.rev' "$repo/flake.lock")
leios_src=$(nix flake prefetch --json "github:input-output-hk/ouroboros-leios/$leios_rev" | jq -r .storePath)
node_rev=$(jq -r '.nodes."cardano-node-leios".locked.rev' "$leios_src/flake.lock")

echo "leios: $leios_rev"
echo "cardano-node: $node_rev"

workdir=$(mktemp -d "${RECORD_WORKDIR:-/tmp}/metsuke-record.XXXXXX")
node_out="$workdir/cardano-node"
nix build "github:intersectmbo/cardano-node/$node_rev#cardano-node" \
  --accept-flake-config -o "$node_out"

# The relay's own scripts, made writable so its pin-config.sh can write the
# config dir it addresses relative to itself.
cp -r "$leios_src/testnet" "$workdir/testnet"
chmod -R u+w "$workdir/testnet"

# Refreshed from the deployed network, not taken as pinned. The snapshot in
# the tag is of whichever testnet was deployed when it was cut; against a
# rolled network every peer's headers fail validation at slot 0
# (NoCounterForKeyHashOCERT) and no chain metric is ever emitted. The node
# binary is pinned and the chain is not, so a re-recording is of whatever the
# network was that day.
"$workdir/testnet/pin-config.sh"

config="$workdir/testnet/config/config.json"
jq --arg port "$METRICS_PORT" '
  .TraceOptions."".backends |= map(
    if startswith("PrometheusSimple ") then sub("[0-9]+$"; $port) else . end
  )' "$config" >"$workdir/config.json"
mv "$workdir/config.json" "$config"

node_dir="$workdir/node"

# Job control in a script, so each background job leads its own process group.
# run-node.sh runs cardano-node in a pipeline under itself; signalling the
# script alone leaves the node holding the database lock, and the restart
# below then dies on that lock while the first node keeps writing the same
# log, a failure that reads as a healthy run.
set -m

# leios-testnet-relay's entrypoint starts a TUI under process-compose and dies
# without a tty; run-node.sh underneath it is the node on its own. It appends
# to node.log, so one file spans both runs.
start_node() {
  CARDANO_NODE="$node_out/bin/cardano-node" \
    SOURCE_DIR="$workdir/testnet" \
    WORKING_DIR="$node_dir" \
    PORT="$PORT" \
    "$workdir/testnet/run-node.sh" >"$workdir/runner.log" 2>&1 &
  node_pid=$!
}
stop_node() {
  [ -n "${node_pid:-}" ] || return 0
  kill -- -"$node_pid" 2>/dev/null || true
  wait "$node_pid" 2>/dev/null || true
  # The endpoint answering is the node still holding its ports and its
  # database; a restart that races it fails on the lock.
  local deadline=$((SECONDS + 60))
  while curl -sf -m 3 "$metrics_url" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$deadline" ] || {
      echo "error: the endpoint still answers 60s after the kill" >&2
      exit 1
    }
    sleep 1
  done
}
trap 'stop_node' EXIT

# Metric present in the body, by name. The endpoint emits no HELP and only
# some TYPE lines, so a name match has to be anchored to the start of a line.
has_metric() { grep -q "^$1[ {]" <<<"$2"; }

# Lines stating a metric, which is what tests/scrape.rs counts: a here-string
# adds the trailing newline the body does not carry, so counting comments out
# alone reports one metric too many.
count_metrics() { grep -cvE '^#|^[[:space:]]*$'; }

# Scrape until $2 says the body is the wanted one, or $1 seconds pass. Prints
# the body it stopped on. Runs under `$( )`, where `exit` would only leave the
# subshell and let the caller report a timeout that did not happen: 1 is the
# timeout, 2 is the relay dying under it, and the caller separates them.
#
# $3 is an optional second predicate for a state waiting cannot leave, and 3
# is what it returns: the body is printed either way, so the caller can say
# what the node had reached when it gave up. $4 is the polling interval in
# seconds. A short chain can finish replay within a single second.
#
# The abort is asked first, because both can hold at once: a node that crosses
# $SYNC_BLOCKS and reaches the tip inside one scrape interval satisfies the
# wanted predicate with a body that is no longer of the state it names. Asked
# in the other order that body is what gets recorded.
scrape_until() {
  local deadline=$((SECONDS + $1)) predicate=$2 abort=${3:-} interval=${4:-1} body
  while [ "$SECONDS" -lt "$deadline" ]; do
    body=$(curl -sf -m 3 "$metrics_url" || true)
    if [ -n "$abort" ] && "$abort" "$body"; then
      printf '%s' "$body"
      return 3
    fi
    if [ -n "$body" ] && "$predicate" "$body"; then
      printf '%s' "$body"
      return 0
    fi
    kill -0 "$node_pid" 2>/dev/null || return 2
    sleep "$interval"
  done
  return 1
}

# The message for whichever way scrape_until gave up, so the specific reason
# is the only one printed.
gave_up() {
  if [ "$1" -eq 2 ]; then
    echo "error: the relay exited, see $node_dir/node.log" >&2
  else
    echo "error: $2, see $node_dir/node.log" >&2
  fi
  exit 1
}

echo
echo "== bootstrapping: syncing from the bootstrap peers =="
start_node

# The threshold body, which is also what leaves the restart below something to
# replay. Not "the first body before any chain metric": the node adopts its
# first block about a second after the tracing system comes up, so against the
# live network that body is a race.
bootstrapping() {
  local height
  height=$(sed -n 's/^cardano_node_metrics_blockNum_int //p' <<<"$1")
  [ -n "$height" ] && [ "$height" -ge "$SYNC_BLOCKS" ]
}
echo "syncing to block $SYNC_BLOCKS"
# A caught-up node is a third state, and its body is not what this cassette
# claims to be. Watched for rather than checked afterwards: at the tip the
# node advances at the chain's own pace, so a SYNC_BLOCKS above it is an hour
# of waiting that was never going to end, and the height it stopped at is the
# one thing that says what to use instead.
caught_up() { grep -q 'CaughtUp' "$node_dir/node.log"; }
# Tested rather than assigned and then read: `set -e` acts on a bare assignment
# from a command substitution, so every non-zero return left the script here
# with none of the diagnosis below reached.
if bootstrap=$(scrape_until 3600 bootstrapping caught_up); then
  status=0
else
  status=$?
fi
case "$status" in
  0) ;;
  3)
    echo "error: caught up at block" \
      "$(sed -n 's/^cardano_node_metrics_blockNum_int //p' <<<"$bootstrap")," \
      "under SYNC_BLOCKS=$SYNC_BLOCKS, so this chain is shorter than that." \
      "Set SYNC_BLOCKS below the height above: the body has to come from a" \
      "node that is still syncing." >&2
    exit 1
    ;;
  *) gave_up "$status" "never reached block $SYNC_BLOCKS" ;;
esac

echo
echo "== replay: restarted onto the database it just built =="
stop_node
start_node

# Replay progress can remain at 100 after the node starts reporting its tip.
# The replay fixture must precede that first chain metric.
replaying() { has_metric cardano_node_metrics_blockReplayProgress_real "$1"; }
has_tip() {
  has_metric cardano_node_metrics_blockNum_int "$1" ||
    has_metric cardano_node_metrics_tipBlock "$1"
}
replay=$(scrape_until 300 replaying has_tip 0.05) || {
  status=$?
  if [ "$status" -eq 3 ]; then
    echo "error: missed ledger replay; increase SYNC_BLOCKS" >&2
    exit 1
  fi
  gave_up "$status" "blockReplayProgress never appeared within 300s"
}

# Keep the previous pair if either capture failed.
printf '%s' "$bootstrap" >"$recordings/leios-testnet-relay-bootstrap.prom"
printf '%s' "$replay" >"$recordings/leios-testnet-relay-replay.prom"

echo
# tests/scrape.rs pins no value out of these two bodies. It asserts which
# metrics each state has, and the counts it derives. The literals it does pin
# come from the hand-captured block producer, which this script never touches.
echo "recorded $(count_metrics <"$recordings/leios-testnet-relay-bootstrap.prom") metrics" \
  "bootstrapping, $(count_metrics <"$recordings/leios-testnet-relay-replay.prom") replaying"
