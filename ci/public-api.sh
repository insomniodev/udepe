#!/usr/bin/env bash
# Fails if the public API of a first-party library names an item from a
# dependency that has to stay an implementation detail.
set -euo pipefail
cd "$(dirname "$0")/.."

status=0
for crate in udepe-transport udepe-relay; do
    # rustdoc's JSON output is unstable. RUSTC_BOOTSTRAP makes the pinned
    # toolchain emit it, so the check sees the API that this compiler builds.
    RUSTC_BOOTSTRAP=1 cargo rustdoc --locked --quiet -p "$crate" -- \
        -Z unstable-options --output-format json
    python3 ci/public-api.py "${CARGO_TARGET_DIR:-target}/doc/${crate//-/_}.json" \
        mio socket2 quinn_udp || status=1
done
exit $status
