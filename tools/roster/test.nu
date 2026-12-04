#!/usr/bin/env nu

use std/assert
use roster.nu *

# fixtures/query-answer.json is a recording: what `main query` wrote against the
# local Leios devnet (docs/research/leios-devnet.md) running leios rc-2026w49,
# cardano-node 11.3.0.164 and cardano-cli 11.7.0.0. It was taken with a rotation
# in flight: pool $POOL had re-registered under $ANNOUNCED in epoch 0, so its
# `futureStakePoolParams` entry is the chain's own and not built here. The other
# two pools announced nothing.
#
# Re-record it from a node at the tip: its syncProgress has to clear `as-file`'s
# own default or every test here refuses it, and `query` names the era because
# `latest` is Conway while the devnet forges Dijkstra.
const ANSWER = path self fixtures/query-answer.json
const ROSTER = path self roster.nu

const POOL = "eb8865c72876f93e07d3db55c14c03a542afa1ab8ad83065723a3204"
const KEY = "0e23eff571532a2e0542b2f7a4e8ae59c1dc40aafdec0ce3a3e2d36d0240e1bbb02d417f56388cd44bd553679e6c6dc40173b5c7dcb94ba6f08a1ba20796d0c243ea2a5e913a8dd0dfce27822405b2daa53c60557645d9320908690e888eefcf189ae3dafcacf645fe57e3dd24307a9542c3bc887b0c7f4bf5c0ab2496ed57e31dbf988aa6c220210d68f4427434ad0b0f7318d743af6b50b8b1cf379a56ff849594019733e24467304dbc04864f0ffe8a96ba2b0251b09f0ae64e5a0b1538a6"
const ANNOUNCED = "06e3641ca56402af915e3a3ccc7f27e718fc86d518ff51aa4a773da3310e9940bbc7d994282561703a26da91dc66e53112c000e89ebcd073c8640ca63b381e6e28987b8f2ac34ecd46fb5d58fa0dad251a142e9ecff0ff283c6613c8359bed0d19da6ba6df01070796b5b690b305b8126e9fa3c7e491651ba48ffe727a4934a220fe8c0499adceaad989abf10884988c13c650fb10da50a05e2fdfd3fd0a3508ec4b9dfeb13170c2148814d48caa14c32da1c381ad17ffec2d53aa81deeec848"
# A pool of the recording that announced nothing.
const QUIET_POOL = "169ff24fd5db8ccf3b2a97dfeb583fd1c5fcefba2389ce3a1a48ae82"

def recorded []: nothing -> record {
  open --raw $ANSWER | from json
}

def generated []: nothing -> record {
  recorded | as-file | from json
}

# The recording with one pool's registered key taken away, as the ledger would
# hold a pool that registered none.
def without-key [pool_id: string]: record -> record {
  update pstate.stakePools { update $pool_id { reject spsBlsKey } }
}

def the-recorded-answer-becomes-a-roster [] {
  let roster = generated
  assert equal ($roster.pools | get $POOL) [$KEY $ANNOUNCED]
  assert equal ($roster.pools | get $QUIET_POOL | length) 1
  assert equal ($roster.pools | columns | length) 3
}

# A roster nobody has updated is a roster that refuses whoever rotated, so where
# it was taken has to travel with it.
def the-tip-the-answer-was-taken-at-travels-with-it [] {
  let roster = generated
  assert equal $roster.epoch 0
  assert equal $roster.slot 511
}

# A pool that registered the same key twice is one key, not two: what the server
# checks is membership.
def a-key-announced-unchanged-is-listed-once [] {
  let pstate = recorded | get pstate
  let unchanged = $pstate.futureStakePoolParams | get $POOL | update blsKey.blsPubKey $KEY

  assert equal (keys-of ($pstate.stakePools | get $POOL) $unchanged) [$KEY]
}

# Either half may be absent, and what is left is still listed.
def each-half-is-listed-without-the-other [] {
  let pstate = recorded | get pstate
  let registered = $pstate.stakePools | get $POOL
  let announced = $pstate.futureStakePoolParams | get $POOL

  assert equal (keys-of $registered null) [$KEY]
  assert equal (keys-of null $announced) [$ANNOUNCED]
  assert equal (keys-of null null) []
}

# A pool only `futureStakePoolParams` names still gets its announced key: the
# roster is the union of both maps.
def a-pool-only-announced-is-listed [] {
  let answer = recorded
  let pstate = $answer.pstate | update stakePools { reject $POOL }
  let roster = $answer | update pstate $pstate | as-file | from json

  assert equal ($roster.pools | get $POOL) [$ANNOUNCED]
}

def a-pool-with-no-key-lists-none [] {
  let registered = recorded | get pstate.stakePools | get $QUIET_POOL | reject spsBlsKey

  assert equal (keys-of $registered null) []
}

# The real network has pools that registered no BLS key, and one of them must
# not cost every other pool its roster: it cannot sign with a key it does not
# have, so it is left out and the rest are listed as before.
def a-pool-with-no-key-is-left-out [] {
  let roster = recorded | without-key $QUIET_POOL | as-file | from json

  assert equal ($roster.pools | columns | length) 2
  assert equal ($roster.pools | columns | any {|pool| $pool == $QUIET_POOL }) false
}

# The other side of that threshold. Every pool at once is the path having moved
# rather than a network of keyless pools, and the roster it would write refuses
# everyone without saying so.
def every-pool-without-a-key-is-an-error [] {
  let answer = recorded
  let stripped = (
    $answer.pstate.stakePools
    | columns
    | reduce --fold $answer {|pool_id, acc| $acc | without-key $pool_id }
    | update pstate.futureStakePoolParams {}
  )

  assert error { $stripped | as-file }
}

# An answer that lists no pool at all takes the same refusal as one where none
# has a key: the roster it would write is the one that refuses everybody.
def an-answer-with-no-pools-is-an-error [] {
  let answer = recorded
  let empty = {stakePools: {}, futureStakePoolParams: {}}

  assert error { {tip: $answer.tip, pstate: $empty} | as-file }
}

# 96 bytes is the compressed encoding the ledger answered with before
# rc-2026w49. A roster carrying one is a roster from the old chain.
def a-key-that-is-not-192-bytes-is-an-error [] {
  let pstate = recorded | get pstate
  let registered = $pstate.stakePools | get $POOL
  let compressed = $KEY | str substring 0..191

  assert error {
    keys-of ($registered | update spsBlsKey.bksKey $compressed) null
  }
  assert error {
    keys-of null {blsKey: {blsPubKey: "abcd"}}
  }
}

def an-answer-missing-a-half-is-an-error [] {
  let answer = recorded
  assert error { {pstate: $answer.pstate} | as-file }
  assert error { {tip: $answer.tip} | as-file }
  assert error { {tip: $answer.tip, pstate: {stakePools: {}}} | as-file }
}

def a-node-still-catching-up-is-an-error [] {
  let syncing = recorded | upsert tip.syncProgress "12.34"

  assert error { $syncing | as-file }
}

# One answer, accepted under one threshold and refused under another, so what
# decides is the threshold and not the shape of the answer. The figure is set
# here rather than taken from the recording, which would only hold while a
# re-recording kept landing in the narrow band between the two.
def the-threshold-is-what-refuses-an-answer [] {
  let behind = recorded | upsert tip.syncProgress "99.85"

  assert equal ($behind | as-file --min-sync 99.8 | from json | get epoch) 0
  assert error { $behind | as-file --min-sync 99.9 }
}

# Refused rather than assumed caught up: a cli that stops reporting it must not
# silently start writing rosters off a node nobody checked.
def an-answer-with-no-sync-figure-is-an-error [] {
  let quiet = recorded | update tip { reject syncProgress }

  assert error { $quiet | as-file }
}

def a-key-that-is-not-a-pool-id-is-an-error [] {
  let answer = recorded
  let renamed = $answer.pstate.stakePools | rename --column {($POOL): "not-a-pool-id"}

  assert error { $answer | update pstate.stakePools $renamed | as-file }
}

# The swap the server's change detection rests on: every `generate` leaves the
# name pointing at a new inode, and leaves no half-written file behind.
def each-generate-replaces-the-file-by-rename [] {
  let dir = mktemp --directory
  let into = $dir | path join roster.json

  ^$nu.current-exe $ROSTER generate $ANSWER $into
  let first = ls --long $into | get 0.inode
  ^$nu.current-exe $ROSTER generate $ANSWER $into
  let second = ls --long $into | get 0.inode

  assert not equal $first $second
  assert equal (ls $dir | get name | path basename) ["roster.json"]
  assert equal (open $into | get epoch) 0
  rm --recursive --force $dir
}

# The ledger state the recording's pool state came out of, with nothing else of
# the dump: `query` reads only the one path, so the rest would only be bytes.
def recorded-ledger []: nothing -> record {
  {stateBefore: {esLState: {delegationState: {pstate: (recorded | get pstate)}}}}
}

# A cardano-cli that fails its first `failures` calls and answers with `ledger`
# and the recorded tip after that, so `query`'s retry can be exercised without a
# node. The counter is a file because each call is its own process, and it is
# shared across the two queries one run makes: the tip query spends the
# failures, the ledger-state query that follows finds the fake already
# answering.
def fake-cli [directory: path, failures: int, ledger: record]: nothing -> nothing {
  recorded | get tip | to json | save --force ($directory | path join tip.json)
  $ledger | to json | save --force ($directory | path join ledger-state.json)
  $failures | into string | save --force ($directory | path join failures)
  let script = $directory | path join cardano-cli
  # A raw string and $FAKE_DIR rather than interpolation: every $ below is the
  # shell's, and nothing here has to be escaped past nu to reach it.
  '#!/bin/sh
count=$(cat "$FAKE_DIR/count" 2>/dev/null || echo 0)
count=$((count + 1))
echo "$count" > "$FAKE_DIR/count"
if [ "$count" -le "$(cat "$FAKE_DIR/failures")" ]; then
  echo "Network.Socket.connect: does not exist" >&2
  exit 1
fi
case "$*" in
  *ledger-state*) cat "$FAKE_DIR/ledger-state.json" ;;
  *) cat "$FAKE_DIR/tip.json" ;;
esac
' | save --force $script
  chmod +x $script
}

# Prepended to PATH rather than replacing it: the fake is a shell script, so it
# needs the coreutils the real environment has, and a PATH holding only the
# fake makes its every read fail into the fallback instead.
def query-with [directory: path, --attempts: int]: nothing -> record {
  with-env {PATH: ([$directory] ++ $env.PATH), FAKE_DIR: $directory} {
    ^$nu.current-exe $ROSTER query dijkstra --socket-path /dev/null --testnet-magic 42 --attempts $attempts --retry-backoff 10ms
  }
  | complete
}

# What `query` writes is what `generate` reads: the pool state comes out of the
# ledger dump whole, and the recording is exactly such an answer.
def a-query-answers-what-generate-reads [] {
  let dir = mktemp --directory
  fake-cli $dir 0 (recorded-ledger)

  let run = query-with $dir --attempts 1

  assert equal $run.exit_code 0
  assert equal ($run.stdout | from json) (recorded)
  rm --recursive --force $dir
}

# A dump that has moved the pool state is named as such, rather than handed on
# for `as-file` to report as a network without keys.
def a-ledger-state-without-the-pool-state-is-an-error [] {
  let dir = mktemp --directory
  fake-cli $dir 0 {stateBefore: {}}

  let run = query-with $dir --attempts 1

  assert not equal $run.exit_code 0
  assert str contains $run.stderr "has no stateBefore.esLState.delegationState.pstate"
  rm --recursive --force $dir
}

# The failure this exists for: a node up but not answering yet, which an
# activation beside it is enough to cause. One transient refusal is absorbed
# and the run still writes a roster.
def a-query-that-fails-once-is-retried [] {
  let dir = mktemp --directory
  fake-cli $dir 1 (recorded-ledger)

  let run = query-with $dir --attempts 3

  assert equal $run.exit_code 0
  assert equal ($run.stdout | from json | get tip.epoch) 0
  assert str contains $run.stderr "attempt 1 of 3 failed"
  rm --recursive --force $dir
}

# And the alarm keeps its meaning: a socket that never answers still fails, so
# a genuinely unreachable node is not retried into silence.
def a-query-that-never-answers-is-still-an-error [] {
  let dir = mktemp --directory
  fake-cli $dir 99 (recorded-ledger)

  let run = query-with $dir --attempts 3

  assert not equal $run.exit_code 0
  assert str contains $run.stderr "does not exist"
  rm --recursive --force $dir
}

# One attempt is the old behaviour, and asking for none is refused rather than
# read as one.
def the-attempt-count-is-what-bounds-the-retry [] {
  let dir = mktemp --directory
  fake-cli $dir 1 (recorded-ledger)

  let once = query-with $dir --attempts 1
  assert not equal $once.exit_code 0
  assert str contains $once.stderr "does not exist"

  let none = query-with $dir --attempts 0
  assert not equal $none.exit_code 0
  assert str contains $none.stderr "cannot be under 1"
  rm --recursive --force $dir
}

def main [] {
  the-recorded-answer-becomes-a-roster
  each-generate-replaces-the-file-by-rename
  the-tip-the-answer-was-taken-at-travels-with-it
  a-key-announced-unchanged-is-listed-once
  each-half-is-listed-without-the-other
  a-pool-only-announced-is-listed
  a-pool-with-no-key-lists-none
  a-pool-with-no-key-is-left-out
  every-pool-without-a-key-is-an-error
  an-answer-with-no-pools-is-an-error
  a-key-that-is-not-192-bytes-is-an-error
  an-answer-missing-a-half-is-an-error
  a-key-that-is-not-a-pool-id-is-an-error
  a-node-still-catching-up-is-an-error
  the-threshold-is-what-refuses-an-answer
  an-answer-with-no-sync-figure-is-an-error
  a-query-answers-what-generate-reads
  a-ledger-state-without-the-pool-state-is-an-error
  a-query-that-fails-once-is-retried
  a-query-that-never-answers-is-still-an-error
  the-attempt-count-is-what-bounds-the-retry
  print "roster: ok"
}
