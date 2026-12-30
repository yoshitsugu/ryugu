#!/usr/bin/env bash
# Run every locally verifiable Ryugu feature. External systems are
# replaced only at their process boundaries: fake Claude Code, fake Rex,
# and fake SSH. Real Rex/SSH/Claude Code/WSL hardware remains Phase 0.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --quiet
cargo build --workspace --quiet
scripts/cargo-deny-check.sh

scripts/e2e.sh
scripts/fault-e2e.sh
scripts/rex-backend-e2e.sh
scripts/rex-interactive-e2e.sh
scripts/rex-restore-e2e.sh
scripts/rex-remote-e2e.sh
scripts/remote-profile-e2e.sh
scripts/pi-relay-e2e.sh
scripts/full-verification.py
scripts/ui-e2e.sh

echo "ALL LOCAL VERIFICATION OK"
