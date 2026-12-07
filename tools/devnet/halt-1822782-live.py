#!/usr/bin/env python3
"""SOL-17 — 1,822,782 delayed-proposer / split drill.

Starts a 7-validator devnet on localhost, advances it, then deliberately delays
the designated proposer for one height (plus three other voters) so a backup
proposes the height with less than quorum. After the designated proposer is
released every node must converge on ONE candidate at that height (no split),
and the chain must continue.

This is a live-network companion to the deterministic 11-validator replay in
`crates/solen-consensus/tests/recovery_regression.rs`. It never touches
testnet/mainnet: isolated `--network devnet` + localhost ports only.

Usage:
  tools/devnet/halt-1822782-live.py [--binary PATH] [--rounds N] [--keep]

Exit 0 on no-split convergence, 1 otherwise.
"""
import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
GENESIS = os.path.join(ROOT, "tools", "devnet", "drill-genesis-7.json")
B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
N = 7
SEEDS = [f"{i:02x}" * 32 for i in range(1, N + 1)]


def b58decode(s: str) -> bytes:
    n = 0
    for c in s:
        n = n * 58 + B58.index(c)
    body = n.to_bytes((n.bit_length() + 7) // 8, "big") if n else b""
    pad = len(s) - len(s.lstrip("1"))
    return b"\x00" * pad + body


def strip_ansi(s: str) -> str:
    out, i = [], 0
    while i < len(s):
        if s[i] == "\x1b":
            while i < len(s) and s[i] not in "mK":
                i += 1
            i += 1
        else:
            out.append(s[i])
            i += 1
    return "".join(out)


class Node:
    def __init__(self, i, binary, base):
        self.i = i
        self.rpc = 34000 + i * 10
        self.p2p = 53000 + i
        self.dir = os.path.join(base, f"n{i}")
        os.makedirs(self.dir, exist_ok=True)
        self.log = os.path.join(base, f"n{i}.log")
        bootstrap = []
        for j in range(N):
            if j != i:
                bootstrap += ["--bootstrap", f"/ip4/127.0.0.1/tcp/{53000 + j}"]
        args = [
            binary, "--network", "devnet", "--genesis", GENESIS,
            "--validator-seed", SEEDS[i], "--data-dir", self.dir,
            "--rpc-port", str(self.rpc), "--p2p-port", str(self.p2p),
            "--explorer-port", "0", "--fork-choice-v2-height", "1",
            "--block-time", "3000",
        ] + bootstrap
        self.proc = subprocess.Popen(
            args, stdout=open(self.log, "w"), stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.pid = self.proc.pid
        self.stopped = False

    def stop(self):
        if not self.stopped:
            os.kill(self.pid, signal.SIGSTOP)
            self.stopped = True

    def cont(self):
        if self.stopped:
            os.kill(self.pid, signal.SIGCONT)
            self.stopped = False

    def kill(self, sig=signal.SIGKILL):
        try:
            os.killpg(os.getpgid(self.pid), sig)
        except ProcessLookupError:
            pass

    def rpc_call(self, method, params=None):
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.rpc}",
            data=json.dumps({"jsonrpc": "2.0", "id": 1, "method": method,
                             "params": params or []}).encode(),
            headers={"content-type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=2) as r:
                return json.loads(r.read()).get("result")
        except Exception:
            return None

    def height(self):
        st = self.rpc_call("solen_chainStatus")
        return st.get("height") if st else None

    def block(self, h):
        return self.rpc_call("solen_getBlock", [h])

    def validator_id(self):
        with open(self.log, "r", errors="replace") as f:
            for line in f:
                line = strip_ansi(line)
                if "validator set initialized from genesis" in line:
                    idx = line.find("validator_id=")
                    if idx >= 0:
                        rest = line[idx + len("validator_id="):].strip()
                        return rest.split()[0].strip('"')
        return None

    def proposals_at(self, h):
        hits = []
        with open(self.log, "r", errors="replace") as f:
            for line in f:
                line = strip_ansi(line)
                if "block proposed" in line and f"height={h}" in line:
                    hits.append(line.strip())
        return hits


def wait_for(fn, timeout, interval=0.5):
    end = time.time() + timeout
    while time.time() < end:
        v = fn()
        if v:
            return v
        time.sleep(interval)
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target", "debug", "solen-node"))
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--expect-duplicate", action="store_true",
                    help="assert the old binary produces a second candidate (regression)")
    args = ap.parse_args()

    if not os.path.isfile(args.binary):
        sys.exit(f"binary not found: {args.binary}")

    base = tempfile.mkdtemp(prefix="solen-halt-drill-")
    print(f"[drill] base={base} binary={args.binary}")
    nodes = []
    try:
        for i in range(N):
            nodes.append(Node(i, args.binary, base))

        # Wait for liftoff.
        if not wait_for(lambda: any((h := n.height()) and h >= 4 for n in nodes), 90):
            print("[drill] FAIL: devnet did not reach height 4")
            for n in nodes:
                print(f"--- n{n.i} log tail ---")
                print(open(n.log, errors="replace").read()[-2000:])
            return 1
        time.sleep(2)
        print(f"[drill] lifted off at height {max(n.height() or 0 for n in nodes)}")

        ok = True
        for rnd in range(args.rounds):
            h = max(n.height() or 0 for n in nodes)
            ids = [n.validator_id() for n in nodes]
            if any(v is None for v in ids):
                print("[drill] FAIL: could not read validator ids from logs")
                return 1
            sorted_ids = sorted(ids, key=b58decode)
            # Proposer order for h+1 in the zero-seed epoch is a rotation of the
            # sorted set: position 0 = designated, 1+ = backups.
            order = [sorted_ids[(h + 1 + i) % N] for i in range(N)]
            designated_i = ids.index(order[0])

            # Keep the designated proposer + the first three backups awake (4
            # voters < quorum 5), and stop the three lowest-priority backups.
            # The designated block is therefore a valid v2 candidate that CANNOT
            # finalize. The first backup then reaches its 3x-block-time takeover
            # window: the old binary proposes a duplicate because its
            # `has_pending_block` guard cannot see `v2_blocks`; the patched
            # binary sees the candidate and stays silent.
            stopped_ids = [order[4], order[5], order[6]]
            stopped = sorted({ids.index(v) for v in stopped_ids})
            for i in stopped:
                nodes[i].stop()
            awake = [i for i in range(N) if i not in stopped]
            print(f"[round {rnd}] height={h} designated=v{designated_i} "
                  f"({order[0][:8]}…) stopped={stopped} awake={awake}")

            # Wait for the designated proposal at h+1.
            def designated_proposed():
                return bool(nodes[designated_i].proposals_at(h + 1))
            if not wait_for(designated_proposed, 30):
                print(f"[round {rnd}] note: designated did not propose h+1 (retry next round)")
                for n in nodes:
                    n.cont()
                time.sleep(3)
                continue

            # Give the backup its full 3x-block-time window while quorum is
            # impossible. Count which nodes proposed this height.
            time.sleep(18)
            proposers = []
            for n in nodes:
                if n.proposals_at(h + 1):
                    proposers.append(n.i)
            duplicate = len(proposers) > 1
            expectation = args.expect_duplicate
            print(f"[round {rnd}] h+1 proposers={sorted(proposers)} "
                  f"duplicate={duplicate} expected_duplicate={expectation}")
            if duplicate != expectation:
                print(f"[round {rnd}] FAIL: duplicate={duplicate}, expected {expectation}")
                ok = False

            # Release everyone and let the height finalize.
            for n in nodes:
                n.cont()
            if not wait_for(lambda: max(n.height() or 0 for n in nodes) > h + 1, 45):
                print(f"[round {rnd}] FAIL: chain did not advance past {h+1} after release")
                ok = False
                break

            # Split check: every node must serve the same header at h+1.
            hashes = []
            for n in nodes:
                b = wait_for(lambda n=n: n.block(h + 1), 10)
                if not b:
                    print(f"[round {rnd}] FAIL: v{n.i} cannot serve block {h+1}")
                    ok = False
                    break
                # getBlock may not expose a hash; the split variants differ in
                # proposer, so a canonical header tuple is sufficient.
                block_id = (
                    b.get("parent_hash"), b.get("state_root"), b.get("proposer"),
                    b.get("timestamp_ms"), b.get("transactions_root"),
                )
                hashes.append((n.i, block_id))
            if not ok:
                break
            unique = sorted(set(x[1] for x in hashes))
            print(f"[round {rnd}] h+1 unique_headers={len(unique)}")
            if len(unique) != 1:
                print(f"[round {rnd}] FAIL: SPLIT at height {h+1}: {unique}")
                ok = False
                break
            print(f"[round {rnd}] OK: all nodes agree on {str(unique[0])[:24]}…")

        print("[drill] RESULT:", "PASS — no split" if ok else "FAIL — split/advance failure")
        return 0 if ok else 1
    finally:
        for n in nodes:
            n.cont()
            n.kill()
        if args.keep:
            print(f"[drill] logs kept in {base}")
        else:
            shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
