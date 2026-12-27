#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")/.."
cargo build --locked -p forge-server --bin forge
bash scripts/build.sh --dev
FORGE_TEST_DEV=1 FORGE_BROWSER_SERVER=target/debug/forge exec python3 -B scripts/process_test.py "$@"
