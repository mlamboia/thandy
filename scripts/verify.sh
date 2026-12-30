#!/usr/bin/env bash
# Full milestone verification. Run from the repository root.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-thandy}"
export CARGO_TERM_COLOR=never

step() {
    printf '\n[verify] %s\n' "$*"
}

step "formatting (cargo fmt --check)"
cargo fmt --all -- --check

step "lints (cargo clippy --workspace --all-targets)"
cargo clippy --workspace --all-targets

step "tests (cargo test --workspace)"
cargo test --workspace

step "performance smoke tests"
cargo test -p thandy-action-engine --test perf
cargo test -p thandy-api-workbench json_tree::tests::flattens_large_documents_within_budget

step "MCP official SDK conformance (skips when the SDK is not cached)"
cargo build -p thandy-mcp
set +e
node scripts/mcp-conformance.mjs --bin "${CARGO_TARGET_DIR}/debug/thandy-mcp"
mcp_status=$?
set -e
if [[ "$mcp_status" -eq 2 ]]; then
    echo "[verify] SKIP: official @modelcontextprotocol/sdk not found in the local npm/npx cache"
elif [[ "$mcp_status" -ne 0 ]]; then
    exit "$mcp_status"
fi

step "capability audit"
python3 scripts/spec_audit.py

step "installer and benchmark script syntax"
bash -n install.sh
python3 -m py_compile scripts/bench-hotkey.py scripts/review.py scripts/spec_audit.py

step "static reviewer"
python3 scripts/review.py --cycle 1 --cycles 1

step "live GUI and IPC smoke test (skips without a display)"
cargo build -p thandy-desktop -p thandy-ctl
./scripts/smoke-gui.sh

if [[ "${THANDY_RELEASE_PERF:-0}" == "1" ]]; then
    step "release performance smoke test"
    cargo test --release -p thandy-action-engine --test perf
fi

step "all verification checks passed"
