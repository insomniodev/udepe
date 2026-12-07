#!/usr/bin/env bash
# Every check a change has to pass, in the order that fails fastest. CI runs
# this script; run it before pushing.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
# The build without the relay.
cargo clippy -p udepe --all-targets --no-default-features --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --no-default-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
ci/public-api.sh
# The libraries as an outside project sees them.
cargo run --locked --manifest-path examples/consumer/Cargo.toml
