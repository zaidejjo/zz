#!/usr/bin/env bash
# =====================================================================
# Type-check chain-length regression guard (J1 / J5).
#
# Generates a chain of n closures (`f0 := |x| { return x }`,
# `fk := |x| { return f{k-1}(x) }`) where each closure's parameter and
# return type unify with the previous one, building an O(n) union-find
# chain in the unifier (crates/zz_unify/src/lib.rs). `resolve` walks the
# chain without path compression, so a naive unifier is O(n²) here.
#
# Times `zz check` at increasing chain lengths; each doubling must stay
# below ~2.5x (a quadratic unifier would be ~4x).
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

TMP="$(mktemp -d -t zz-typecheck-chain.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

# Build a closure chain of length n:
#   f0 := |x| { return x }
#   fk := |x| { return f{k-1}(x) }
#   result := f{n-1}(1); println(result)
gen_chain() {
    local n="$1" out="$2"
    {
        echo "func main() {"
        echo "    f0 := |x| { return x }"
        local i
        for ((i = 1; i < n; i++)); do
            printf '    f%d := |x| { return f%d(x) }\n' "$i" "$((i - 1))"
        done
        echo "    result := f$((n - 1))(1)"
        echo "    println(result)"
        echo "}"
    } > "$out"
}

# Time `zz check <file>` in milliseconds; dies (non-zero) on check failure.
check_ms() {
    local out="$1" start end rc
    start="$(date +%s%N)"
    "$ZZ" check "$out" >"$TMP/check.log" 2>&1
    rc=$?
    end="$(date +%s%N)"
    if [ $rc -ne 0 ]; then
        echo "error: zz check failed for $out — see $TMP/check.log" >&2
        cat "$TMP/check.log" >&2
        return 1
    fi
    echo $(( (end - start) / 1000000 ))
}

echo "typecheck_chain: zz check timing ($ZZ, best-of-3 per length)"
echo "  flag: any doubling with ratio >= 2.5x (2500‰; quadratic ≈ 4000‰)"

# Best-of-3 per length to tame host noise (see bench/vm_perf.sh methodology).
check_best_ms() {
    local out="$1" best=-1 r ms rc
    for r in 1 2 3; do
        local start end
        start="$(date +%s%N)"
        "$ZZ" check "$out" >"$TMP/check.log" 2>&1
        rc=$?
        end="$(date +%s%N)"
        if [ $rc -ne 0 ]; then
            echo "error: zz check failed for $out — see $TMP/check.log" >&2
            cat "$TMP/check.log" >&2
            return 1
        fi
        ms=$(( (end - start) / 1000000 ))
        [ $best -lt 0 -o "$ms" -lt "$best" ] && best="$ms"
    done
    echo "$best"
}

prev_n=0
prev_ms=0
fail=0
for n in 3000 6000; do
    gen_chain "$n" "$TMP/chain_$n.zz"
    ms="$(check_best_ms "$TMP/chain_$n.zz")"
    echo "  n=$n : $ms ms"
    if [ "$prev_n" -gt 0 ]; then
        ratio="$(( ms * 1000 / prev_ms ))"
        echo "       ratio vs n=$prev_n: $ratio‰"
        if [ "$ratio" -ge 2500 ]; then
            echo "REGRESSION: super-linear check-time growth ($ratio‰ >= 2500‰)" >&2
            fail=1
        fi
    fi
    prev_n="$n"
    prev_ms="$ms"
done

if [ "$fail" -ne 0 ]; then
    echo "FAIL" >&2
    exit 1
fi
echo "PASS: check time grows roughly linearly across chain lengths"
