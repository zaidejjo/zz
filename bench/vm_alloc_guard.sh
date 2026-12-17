#!/usr/bin/env bash
# =====================================================================
# VM allocation / timing regression guard (J5).
#
# Mirrors bench/phase4/run.sh (heap_buf == 0 guard for AOT) but for the VM.
# Runs bench/vm_alloc_guard.zz — a tight loop that builds + reads a small
# array n times — at n and 2n, and asserts runtime scales linearly:
# ratio(t2n / tn) must stay below ~2.5x (quadratic behaviour would be ~4x).
#
# Each length is run best-of-3; the fixture prints its own inner elapsed ms
# (time.now_ms(), excludes zz startup/compile overhead) which this script
# parses. Outputs a small table and exits non-zero on a regression.
# =====================================================================
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
ZZ="$ROOT/target/debug/zz"
[ -x "$ZZ" ] || ZZ="$ROOT/target/release/zz"
if [ ! -x "$ZZ" ]; then
    echo "error: zz binary not found (cargo build -p zz_cli)" >&2
    exit 1
fi

N=100000
TMP="$(mktemp -d -t zz-vm-alloc-guard.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

# Emit two copies of the fixture, one at n and one at 2n.
sed "s/n := 100000/n := $N/" "$HERE/vm_alloc_guard.zz" > "$TMP/guard_n.zz"
sed "s/n := 100000/n := $((N * 2))/" "$HERE/vm_alloc_guard.zz" > "$TMP/guard_2n.zz"

# Best-of-3 over the fixture's own inner elapsed ms.
run_best_ms() {
    local f="$1" best=-1 out ms r
    for r in 1 2 3; do
        out="$("$ZZ" run "$f" 2>/dev/null | grep 'vm_alloc_guard:' || true)"
        [ -n "$out" ] || { echo "error: no vm_alloc_guard output from $f (run $r)" >&2; return 1; }
        ms="$(echo "$out" | sed -n 's/.*vm_alloc_guard: \([0-9]*\)ms.*/\1/p')"
        [ -n "$ms" ] || { echo "error: could not parse ms from: $out" >&2; return 1; }
        [ $best -lt 0 -o "$ms" -lt "$best" ] && best="$ms"
    done
    echo "$best"
}

echo "vm_alloc_guard: n=$N vs 2n=$((N * 2)) ($ZZ, best-of-3 on inner ms)"
tn="$(run_best_ms "$TMP/guard_n.zz")"
t2n="$(run_best_ms "$TMP/guard_2n.zz")"
echo "  n  : $tn ms"
echo "  2n : $t2n ms"

# Ratio in per-mille (avoids awk/float): ratio < 2500‰ == < 2.5x.
ratio="$(( t2n * 1000 / tn ))"
echo "  ratio: $ratio‰ (2.5x = 2500‰, quadratic ≈ 4000‰)"

if [ "$ratio" -ge 2500 ]; then
    echo "REGRESSION: runtime ratio $ratio‰ >= 2.5x (quadratic would be ~4000‰)" >&2
    exit 1
fi
echo "PASS: linear scaling (ratio $ratio‰ < 2500‰)"
