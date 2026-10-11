#!/bin/sh
# Use the inherited Cargo target directory and preserve each feature-set binary separately.
set -eu
cd "$(dirname "$0")"
out="$(pwd)/../../.statecraft/state/evidence/n3-binaries"
mkdir -p "$out"
target="$(cargo +1.95.0 metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
for consumer in rahi rauthy; do
    cargo +1.95.0 build --locked --release -j 4 -p n3-node --bin n3-node --features "$consumer"
    cp "$target/release/n3-node" "$out/n3-node-$consumer"
done
cargo +1.95.0 build --locked --release -j 4 -p n3-node --bin s3-restore-probe --features rahi
cp "$target/release/s3-restore-probe" "$out/s3-restore-probe"
cargo +1.95.0 build --locked --release -j 4 -p n3-harness
cp "$target/release/n3-harness" "$out/n3-harness"
printf 'Binaries: %s\n' "$out"
