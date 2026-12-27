default: build

build:
    cargo build --locked -p forge-server --bin forge

test:
    cargo test --locked --workspace --no-fail-fast

lint:
    cargo fmt --all -- --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo clippy --locked --target wasm32-unknown-unknown -p forge-client -p forge-documents -- -D warnings

wasm:
    bash scripts/build.sh --dev

release:
    bash scripts/build.sh

alias max := release

verify:
    python3 -I -B scripts/build.py --verify

browser-release: verify
    FORGE_TEST_DEV=0 FORGE_BROWSER_SERVER=target/release/forge python3 -B scripts/browser.py

gz:
    bash scripts/build.sh --compress

soak:
    FORGE_SOAK=1 FORGE_SOAK_LARGE=1 cargo test --locked -p forge-server --test soak -- --nocapture --test-threads=1

browser: build wasm
    FORGE_TEST_DEV=1 python3 -B scripts/browser.py

math-visual: wasm
    python3 -B scripts/math_visual.py

run: wasm
    FORGE_STATIC_DIR="$PWD/target/forge-dev/static" cargo run --locked -p forge-server --bin forge

smoke:
    bash scripts/smoke.sh

e2e:
    bash scripts/e2e.sh

e2e-release: verify
    python3 -B scripts/release_test.py
    FORGE_TEST_DEV=0 FORGE_BROWSER_SERVER=target/release/forge python3 -B scripts/process_test.py

check: lint test e2e soak

fmt:
    cargo fmt --all
