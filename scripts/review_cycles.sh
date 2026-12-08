#!/usr/bin/env bash
# Runs repeated reviewer cycles and records a compact, auditable log.
#
# Each cycle performs formatting, workspace tests, the capability audit and an
# independent static reviewer. Clippy runs every fifth cycle (and on the final
# one) to keep the loop fast while still catching lint regressions early.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

CYCLES="${1:-20}"
if ! [[ "$CYCLES" =~ ^[1-9][0-9]*$ ]]; then
    echo "usage: $0 [positive cycle count]" >&2
    exit 2
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-thandy}"
export CARGO_TERM_COLOR=never
mkdir -p reports
LOG="reports/review-cycles.log"
: >"$LOG"

started_at="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
printf 'THANDY REVIEW CYCLES\nstarted=%s cycles=%s\n\n' "$started_at" "$CYCLES" | tee -a "$LOG"

failures=0
for cycle in $(seq 1 "$CYCLES"); do
    printf 'cycle %02d/%02d ... ' "$cycle" "$CYCLES" | tee -a "$LOG"
    cycle_start=$(date +%s)
    if ! cargo fmt --all -- --check >>"$LOG" 2>&1; then
        printf 'FAIL (fmt)\n' | tee -a "$LOG"
        failures=$((failures + 1))
        continue
    fi
    if ! cargo test --workspace --quiet >>"$LOG" 2>&1; then
        printf 'FAIL (tests)\n' | tee -a "$LOG"
        failures=$((failures + 1))
        continue
    fi
    if (( cycle % 5 == 0 )) || (( cycle == CYCLES )); then
        if ! cargo clippy --workspace --all-targets >>"$LOG" 2>&1; then
            printf 'FAIL (clippy)\n' | tee -a "$LOG"
            failures=$((failures + 1))
            continue
        fi
    fi
    if ! python3 scripts/spec_audit.py >>"$LOG" 2>&1; then
        printf 'FAIL (audit)\n' | tee -a "$LOG"
        failures=$((failures + 1))
        continue
    fi
    if ! python3 scripts/review.py --cycle "$cycle" --cycles "$CYCLES" >>"$LOG" 2>&1; then
        printf 'FAIL (review)\n' | tee -a "$LOG"
        failures=$((failures + 1))
        continue
    fi
    cycle_end=$(date +%s)
    printf 'PASS (%ss)\n' "$((cycle_end - cycle_start))" | tee -a "$LOG"
done

finished_at="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
printf '\nfinished=%s failures=%d\n' "$finished_at" "$failures" | tee -a "$LOG"
if (( failures > 0 )); then
    exit 1
fi
