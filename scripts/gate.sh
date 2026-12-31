#!/usr/bin/env bash
# The gate: run once per tip before merge. Prints `GATE OK` last on success.
# Needs macFUSE: the tests mount a simulated phone under /Volumes.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

if ! cargo metadata --format-version 1 --locked >/dev/null; then
    echo 'GATE: .cargo/config.toml is missing or the lock is out of date: see README' >&2
    exit 1
fi
if git grep -nIE '/Volumes/DAT[A]|/Users/[a-z]' -- .; then
    echo 'GATE: machine-specific path in a committed file' >&2
    exit 1
fi
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
echo "GATE OK"
