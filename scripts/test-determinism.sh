#!/usr/bin/env bash
# test-determinism.sh - attendance hook for test determinism (SOUL 22).
#
# Why this exists: a fix without a check is a wish, not a state. The
# cost.rs env race was "fixed" on 2026-09-17 (commit f2e3829) but never landed
# on main, so on 2026-12-05 the same test was red in 3 of 10 default-parallel
# runs again. Merging the fix is half the job; the other half is being able to
# notice when it silently comes back.
#
# Usage:  scripts/test-determinism.sh [rounds]     (default 5)
# Exit:   0 = every round green, 1 = at least one round red, 2 = setup error
# Output: one line per round + a final verdict line (machine readable).
set -uo pipefail

ROUNDS="${1:-5}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO" || { echo "SETUP_ERROR: cannot cd to repo"; exit 2; }

if ! command -v cargo >/dev/null 2>&1; then
    echo "SETUP_ERROR: cargo not found"
    exit 2
fi

FAILURES=0
for i in $(seq 1 "$ROUNDS"); do
    # Default parallelism on purpose: the check must reproduce what a plain
    # `cargo test` does, not the single-threaded variant that always passes.
    out="$(cargo test --offline 2>&1)"
    summary="$(printf '%s' "$out" | grep -E '^test result:' | head -1)"
    if printf '%s' "$summary" | grep -q 'FAILED'; then
        FAILURES=$((FAILURES + 1))
        echo "round $i: RED  | $summary"
        printf '%s' "$out" | grep -A3 '^failures:' | head -6
    else
        echo "round $i: GREEN | $summary"
    fi
done

echo "VERDICT: rounds=$ROUNDS failed=$FAILURES"
if [ "$FAILURES" -gt 0 ]; then
    echo "RESULT: FAIL - test suite is not deterministic under default parallelism"
    exit 1
fi
echo "RESULT: PASS - all rounds green"
exit 0
