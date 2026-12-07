#!/usr/bin/env bash
# SOL-17 — deterministic 1,822,782 split replay (old vs patched).
#
# Runs the 11-validator in-process replay from
# crates/solen-consensus/tests/recovery_regression.rs against a source tree.
# On 29d3022 (old binary) the unquorumed sync path puts two state-equivalent
# blocks into different nodes' chains (split). On the recovery branch it
# rejects them and all validators converge on one hash.
#
# Usage:
#   tools/devnet/halt-1822782-replay.sh --src . --expect pass
#   tools/devnet/halt-1822782-replay.sh --src /tmp/solen-base --expect fail
#
# The old source tree must contain the regression test file; this script copies
# it in when missing. Build-only; no production access.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SRC="$ROOT"
EXPECT="pass"
TEST="eleven_validator_replay_rejects_unquorumed_split_and_converges"

while [ $# -gt 0 ]; do
  case "$1" in
    --src) SRC="$2"; shift 2 ;;
    --expect) EXPECT="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

TEST_DIR="$SRC/crates/solen-consensus/tests"
TEST_FILE="$TEST_DIR/recovery_regression.rs"
[ -d "$TEST_DIR" ] || { echo "not a Solen source tree: $SRC" >&2; exit 2; }
if [ ! -f "$TEST_FILE" ]; then
  cp "$ROOT/crates/solen-consensus/tests/recovery_regression.rs" "$TEST_FILE"
  echo "[replay] copied regression test into $SRC"
fi

CARGO_CMD="${CARGO_CMD:-cargo}"

echo "[replay] src=$SRC expect=$EXPECT test=$TEST"
# shellcheck disable=SC2086  # CARGO_CMD may be "cargo +stable"
if $CARGO_CMD test -p solen-consensus --test recovery_regression -- --exact "$TEST"; then
  RESULT=pass
else
  RESULT=fail
fi

echo "[replay] result=$RESULT expected=$EXPECT"
if [ "$RESULT" = "$EXPECT" ]; then
  if [ "$RESULT" = "fail" ]; then
    echo "[replay] OK: old tree reproduced the split (unquorumed sync accepted)."
  else
    echo "[replay] OK: patched tree rejects the split and converges."
  fi
  exit 0
fi
echo "[replay] MISMATCH: result=$RESULT expected=$EXPECT" >&2
exit 1
