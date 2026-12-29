#!/usr/bin/env bash
# Tests and builds pool-proxy and writes a standalone executable for deploy/install-pool-rs.sh.
set -euo pipefail

version=${1:?version}
root=${2:-${AGENT_POOLS_ROOT:-$HOME/AgentPools}}
output=${3:-$root/build/pool-proxy}
repo=$(cd "$(dirname "$0")/.." && pwd)

cd "$repo"
# Its own workspace, built into the common target directory.
cargo test --locked --manifest-path pool-proxy/Cargo.toml --target-dir target --no-fail-fast
cargo build --locked --release --manifest-path pool-proxy/Cargo.toml --target-dir target
mkdir -p "$(dirname "$output")"
cp -f "$repo/target/release/pool-proxy" "$output"
chmod 755 "$output"
printf 'Built Rust pool-proxy %s for install version %s\n' "$output" "$version"
