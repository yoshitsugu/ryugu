#!/usr/bin/env bash
# Dependency policy check: advisories, licenses, bans, and sources.
# Installs cargo-deny into ~/.cargo/bin if it is not already available.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

if ! command -v cargo-deny >/dev/null 2>&1; then
    cargo install --locked cargo-deny
fi

cargo deny --version
cargo deny check
