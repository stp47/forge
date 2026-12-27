# Build and test

For a prebuilt binary, follow [Installation](installation.md). To build from source, use Linux compatible with the deployment host. Run commands from the repository root.

You need stable Rust with rustup, a C compiler, binutils, Python 3.11+, Brotli and Zopfli Python modules, Binaryen (`wasm-opt`) and `just`. Tests also use Git, Bubblewrap and Linux user namespaces.

## Release

Match `wasm-bindgen-cli` to `Cargo.lock`. Skip the installation command if the correct version is already on `PATH`.

```sh
rustup target add wasm32-unknown-unknown
rustup component add clippy rustfmt
version=$(python3 -c 'import tomllib; print(next(p["version"] for p in tomllib.load(open("Cargo.lock","rb"))["package"] if p["name"]=="wasm-bindgen"))')
cargo install --locked wasm-bindgen-cli --version "=$version"
python3 -c 'import tomllib, brotli, zopfli.gzip'
wasm-opt --version
just check
just release
just e2e-release
```

`just check` runs formatting, Clippy for Linux and WebAssembly, workspace tests, a development WASM build, process tests and load tests. `just e2e-release` checks the release, rejects modified artifacts and exercises disconnects, shutdown and recovery against a local model fixture.

Keep the checkout, `target/release/forge`, `target/forge-web-assets.json`, `target/forge-release.json` and the generated `static/` tree together. Run `just verify` to check consistency with local sources before [installation](installation.md#install-dependencies).

Without `just`, use `bash scripts/build.sh` and `python3 -I -B scripts/build.py --verify`. On smaller hosts try `CARGO_BUILD_JOBS=2 BINARYEN_CORES=2 just release`. Leave Cargo profile and Rust flag overrides unset for a standard build.

## GitHub Releases

Run **Actions → Release → Run workflow** to test a branch and download the Linux archive and checksum without publishing. The workflow builds for Debian 12 amd64 with a generic CPU target and the `just release` profiles. Keep the Rust version in `.github/workflows/ci.yml` aligned with the image in `.github/workflows/release.yml`.

To publish, update the workspace version in `Cargo.toml` and `Cargo.lock`, then push the matching tag `vX.Y.Z`. Restrict release tags to trusted maintainers and prevent updates and deletions.

The [distribution check](../scripts/release_test.py) enforces Rust optimization level 3, one codegen unit and abort on panic. The server uses fat LTO. Both WASM modules use `wasm-max` and Binaryen `-O3` without SIMD128.

Publication requires CI, archive verification, a [deployment test](../scripts/install_test.py) in a disposable container and process tests on the packaged server. Only the publishing job has write access. It rechecks the archive, checksum and tag commit before creating the release.

To test packaging locally after a release build, run `bash scripts/package.sh v0.1.0` with the current version in a clean Git checkout on Linux x86-64. The archive in `target/dist/` includes the server, browser assets, deployment templates, installation checker and source files needed for verification. Users can [install it](installation.md) without Rust.

## Development

| Command | Purpose |
| --- | --- |
| `just lint` / `just test` | Run formatting and Clippy checks / workspace tests |
| `just wasm` | Build both browser modules in `target/forge-dev/static` |
| `just run` | Start a debug server with the development assets and normal runtime settings |
| `just soak` | Exercise storage, concurrent turns and reconnects |
| `just browser-release` | Run the Linux Chromium suite against a verified release |

Use separate credentials, data and projects for development. Point `FORGE_ENV_FILE` and `FORGE_TOKEN_FILE` at private files owned by the process user. Set `FORGE_DATA_DIR` to a directory owned by that user with mode `0700` and `FORGE_PROJECTS_DIR` to a writable workspace. For a manual launch, point `FORGE_STATIC_DIR` at the matching assets. See [HTTP listener](architecture.md#http-listener) for network settings.

Run `target/release/forge --check-config` with the same environment and user to validate configuration and access to existing directories before startup.

Edit HTML, CSS and JavaScript in `crates/client/web/`. Keep the fonts and favicon in `static/`. The build generates the remaining files in `static/` for release or `target/forge-dev/static/` for development. Deploy server and client from the same build.

The HTML entry point revalidates on each load. Asset URLs include the first 128 bits of the content SHA-256 digest. The server verifies the digest before allowing a year of immutable caching. Preserve those paths and cache headers at the proxy. The early WASM fetch is the only inline script. Its exact SHA-256 is pinned in the server CSP and checked by `scripts/process_test.py`.

## Browser checks

Browser tests use local fixtures. Install Python dependencies in a virtual environment. The Chromium suite needs a separate `chromium` executable on `PATH` or an explicit `FORGE_CHROMIUM` path.

`just browser` builds the development client and server. `just browser-release` tests an existing release. Both use `websocket-client` and write screenshots and a JSON report to `.recon/shots/`. Run `python3 -B scripts/browser.py --help` for optional groups. Selecting a group still runs the shared session flow.

```sh
python3 -m pip install websocket-client playwright pillow brotli zopfli
python3 -m playwright install --only-shell chromium firefox webkit
```

The Playwright probes below default to Chromium and the release build. Use `--browser firefox` or `--browser webkit` to switch engines and `--executable PATH` for a custom Playwright browser location. The PDF fixture and pinch gesture check require Chromium. After `just wasm`, add `--pkg target/forge-dev/static/pkg` to test the development build.

```sh
python3 -B scripts/client_perf.py --ui --locale en-US --width 390 --runs 1
python3 -B scripts/client_perf.py --ui --locale ru-RU --width 360 --runs 1
python3 -B scripts/client_perf.py --render --width 360 --runs 1
python3 -B scripts/client_perf.py --documents --runs 3
```

For a live reconnect check, run `FORGE_BROWSER_SERVER=target/release/forge python3 -B scripts/process_test.py --serve 180` and pass the printed port to `python3 -B scripts/client_perf.py --live-port PORT`.

Compare compiler settings on the target hardware. Use `python3 -B scripts/process_test.py --compare BIN1 BIN2` for server binaries and `python3 -B scripts/wasm_bench.py PKG1 PKG2` for browser packages. Measure startup, rendering and compressed size together. Optional build flags include `FORGE_TARGET_CPU=native`, `FORGE_SIMD=1` and `FORGE_PANIC_ABORT=0`.

## MathML visual checks

The probe runs the WASM client in headless Chromium, Firefox and WebKit with a mock chat and bundled fonts. Run `just math-visual` after installing the browser tools above.

Inspect the PNGs and per-formula JSON in `target/math-visual/`. Control images isolate visual effects. A pixel difference alone cannot establish correctness. For a strict comparison, keep the reviewed output, rebuild with `just wasm` and run the following in the same browser and OS environment.

```sh
python3 -B scripts/math_visual.py --baseline target/math-visual --out target/math-current
```

Pass `--browser chromium`, `--browser firefox` or `--browser webkit` to test one engine. Use `--chromium PATH`, `--firefox PATH` or `--webkit PATH` for Playwright executables outside the default cache. Use `--pkg static/pkg` for a release build. Verify Safari-specific behavior on Apple hardware.

For the development build, run `python3 -B scripts/math_visual.py --full` for the [extended corpus](../scripts/math_cases.py). Open `target/math-matrix/index.html` or inspect `matrix.csv`. The audit checks operand counts, expected text, layout and selected visual effects. It writes the report before returning a nonzero exit code on failure. Review flagged accents and overflow in the screenshots. Keep full and smoke baselines separate.

## Fonts

[New Computer Modern Math Regular](../THIRD-PARTY.md#fonts) supplies formulas and math text. Cyrillic math text uses system serif. Code and tool output use JetBrains Mono Regular with a system monospace fallback. The UI uses system fonts.

Preserve all OpenType tables and version the WOFF2 URL when updating a font. To reproduce the math asset, use FontTools 4.63.0 and Brotli 1.2.1 with `NewCMMath-Regular.otf` from New Computer Modern 8.1.1 (internal version 4.0, SHA-256 `d66ac1cc91c55c24d3636ae2df1238076debdff51841f9893fc5419cc2df3df7`).

```python
from fontTools.ttLib import TTFont

with TTFont("NewCMMath-Regular.otf", lazy=True, recalcTimestamp=False) as font:
    font.flavor = "woff2"
    font.save("newcm-math-8.1.1.woff2")
```
