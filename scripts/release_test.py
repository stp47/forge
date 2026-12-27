import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

import build


def check_distribution():
    overrides = sorted(key for key, value in os.environ.items() if value and (
        key.endswith("RUSTFLAGS") or key.startswith("CARGO_PROFILE_")
        or key in {"FORGE_TARGET_CPU", "FORGE_PANIC_ABORT", "FORGE_SIMD"}
    ))
    if overrides:
        sys.exit(f"unexpected distribution overrides: {', '.join(overrides)}")
    profiles = tomllib.loads((build.ROOT / "Cargo.toml").read_text())["profile"]
    expected = {"opt-level": 3, "lto": "fat", "codegen-units": 1, "strip": True, "panic": "abort"}
    if profiles["release"] != expected:
        sys.exit("unexpected server distribution profile")
    if profiles["wasm-max"] != {"inherits": "release", "lto": False, "strip": "debuginfo"}:
        sys.exit("unexpected WebAssembly distribution profile")
    server, web = build.read(build.RELEASE), build.read(build.WEB)
    if server["cpu"] != "generic" or server["rustc"] != web["rustc"]:
        sys.exit("expected a generic CPU build with one Rust toolchain")
    flags = web["opt_flags"]
    if (web["simd"] or "--enable-simd" in flags or "--converge" in flags
            or [flag for flag in flags if flag.startswith("-O")] != ["-O3"]):
        sys.exit("expected wasm-opt -O3 without SIMD or convergence passes")
    print(f"PASS generic server, fat LTO, wasm-max, {web['bindgen']}, {web['binaryen']} -O3")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--distribution", action="store_true", help="require the GitHub release profiles")
    args = parser.parse_args()
    if not __debug__:
        sys.exit("enable Python assertions to check release artifacts")
    build.verify()
    if args.distribution:
        check_distribution()
    with tempfile.TemporaryDirectory(prefix="forge-artifacts-") as work:
        root = Path(work)
        manifest = build.read(build.RELEASE)["contents"]
        web = build.read(build.WEB)
        paths = {**manifest["server"], **web["sources"], **manifest["static"], **manifest["templates"]}
        for name in [*paths, "scripts/build.py", "scripts/precompress.py",
                     "target/forge-release.json", "target/forge-web-assets.json", "target/release/forge"]:
            dest = root / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(build.ROOT / name, dest)

        def verify(valid):
            check = subprocess.run([sys.executable, "-I", "-B", "scripts/build.py", "--verify"],
                                   cwd=root, capture_output=True, text=True)
            if check.returncode != (0 if valid else 1) or "Traceback" in check.stderr:
                raise AssertionError((valid, check.returncode, check.stdout, check.stderr))

        verify(True)
        for name in ["Cargo.lock", "crates/web/src/lib.rs", "crates/documents/src/lib.rs",
                     "crates/server/src/lib.rs", "crates/client/src/lib.rs", "crates/protocol/src/lib.rs",
                     "scripts/precompress.py", "static/pkg/forge_client_bg.wasm.gz",
                     "vendor/pulldown-latex/src/lib.rs", "target/release/forge", "static/app.css",
                     "crates/client/web/boot.js", "static/index.html",
                     "static/pkg/forge_client.js", "static/pkg/forge_documents_bg.wasm.br"]:
            path = root / name
            stamp = path.stat().st_mtime_ns
            with path.open("ab") as f:
                f.write(b"changed")
            os.utime(path, ns=(stamp, stamp))
            verify(False)
            shutil.copy2(build.ROOT / name, path)
        path = root / "target/forge-web-assets.json"
        web["profile"] = "wasm-dev"
        path.write_text(json.dumps(web))
        verify(False)
        shutil.copy2(build.WEB, path)
        verify(True)
        static = root / "static"
        templates = root / "crates/client/web"
        compressed = static / "app.css.br"
        stamp = compressed.stat().st_mtime_ns
        os.utime(compressed, ns=(1, 1))
        verify(False)
        os.utime(compressed, ns=(stamp, stamp))
        build.render_assets(static, templates)
        assert all(build.sha(root / path) == digest for path, digest in manifest["static"].items())
        original = {name: build.sha(static / name) for name in build.ENTRIES}

        def changed():
            build.render_assets(static, templates)
            return {name for name, old in original.items() if build.sha(static / name) != old}

        font = next((static / "font").glob("*.woff2"))
        source = font.read_bytes()
        font.write_bytes(source + b"changed")
        assert changed() == {"app.css", "index.html"}
        font.write_bytes(source)
        assert not changed()
        module = static / "pkg/forge_documents_bg.wasm"
        source = module.read_bytes()
        module.write_bytes(source + b"changed")
        assert changed() == {"pkg/document-worker.js", "boot.js", "index.html"}
        shutil.copy2(build.STATIC / "pkg/forge_documents_bg.wasm", module)
        assert not changed()
        for name in build.ENTRIES:
            shutil.copystat(build.STATIC / name, static / name)
        verify(True)
        (static / "pkg/forge_documents.js").unlink()
        verify(False)
    print("PASS release checks reject changed sources, assets, binary and dev profiles")


if __name__ == "__main__":
    main()
