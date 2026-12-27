#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")/.."

echo "smoke: engine turn integration"
cargo test --locked -p forge-server --test engine_turn -- --nocapture --test-threads=1 "$@"

echo "smoke: http surface"
cargo test --locked -p forge-server --test e2e -- --test-threads=1 "$@"
