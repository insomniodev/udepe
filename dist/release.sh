#!/usr/bin/env bash
# Builds the release artifacts of the current commit into target/dist:
#
#   udepe              the stripped binary
#   udepe.debug        its debug symbols, for `addr2line -e udepe.debug <address>`
#   dependencies.txt   every crate compiled into it, with version
#   SHA256SUMS         checksums of the three
#
# The binary is built twice, in two build directories, and the script fails
# if the two differ: an artifact that cannot be rebuilt bit for bit cannot be
# checked against its source.
#
#   dist/release.sh
set -euo pipefail
cd "$(dirname "$0")/.."

# Untracked files count too: a stray Cargo configuration would change the
# build without changing the commit.
if [ -n "$(git status --porcelain)" ]; then
    echo "uncommitted or untracked files: a release is built from a commit alone" >&2
    exit 1
fi

out=target/dist
rm -rf "$out"
mkdir -p "$out"

# The same paths in both builds' debug information, wherever they run.
export RUSTFLAGS="--remap-path-prefix=$PWD=. --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
# The commit comes from the tree that was just checked, not from whatever
# the build finds.
UDEPE_COMMIT=$(git rev-parse --short=12 HEAD)
export UDEPE_COMMIT

for build in a b; do
    cargo build --release --locked -p udepe --target-dir "target/release-$build"
done
if ! cmp "target/release-a/release/udepe" "target/release-b/release/udepe"; then
    echo "the two builds differ: not reproducible" >&2
    exit 1
fi

objcopy --only-keep-debug target/release-a/release/udepe "$out/udepe.debug"
objcopy --strip-debug --strip-unneeded target/release-a/release/udepe "$out/udepe"
objcopy --add-gnu-debuglink="$out/udepe.debug" "$out/udepe"

cargo tree --locked -p udepe --edges normal --prefix none --format '{p}' |
    sed 's/ (.*//' | sort -u >"$out/dependencies.txt"

(cd "$out" && sha256sum udepe udepe.debug dependencies.txt >SHA256SUMS)
"$out/udepe" --version
cat "$out/SHA256SUMS"
