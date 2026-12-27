"""Build the two web modules and server. No build-time dependency downloads outside Cargo."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target"
STATIC = ROOT / "static"
TEMPLATES = ROOT / "crates/client/web"
ENTRIES = ("pkg/document-worker.js", "boot.js", "app.css", "index.html")
DEV_STATIC = TARGET / "forge-dev/static"
WASM = "wasm32-unknown-unknown"
MODULES = ("forge_client", "forge_documents")
BINARY = TARGET / "release/forge"
WEB = TARGET / "forge-web-assets.json"
DEV_WEB = TARGET / "forge-dev-assets.json"
RELEASE = TARGET / "forge-release.json"
PACKAGES = {
    "web": ("crates/client", "crates/documents", "crates/protocol", "vendor/pulldown-latex"),
    "server": ("crates/server", "crates/protocol", "crates/web"),
}


def run(*args, **kwargs):
    subprocess.run(args, check=True, cwd=ROOT, **kwargs)


def version(*args):
    return subprocess.check_output(args, text=True, cwd=ROOT).strip()


def sha(path):
    if path.is_symlink() or not path.is_file():
        sys.exit(f"expected regular file: {path}")
    return hashlib.sha256(path.read_bytes()).hexdigest()


def inventory(paths):
    return {path.relative_to(ROOT).as_posix(): sha(path) for path in sorted(paths)}


def files(directory):
    if not directory.is_dir() or directory.is_symlink():
        sys.exit(f"missing or invalid directory: {directory}")
    for path in directory.rglob("*"):
        if path.is_symlink() or not path.is_dir():
            yield path


def sources(kind):
    paths = [ROOT / "Cargo.toml", ROOT / "Cargo.lock"]
    for entry in PACKAGES[kind]:
        package = ROOT / entry
        paths.append(package / "Cargo.toml")
        paths.extend(files(package / "src"))
        if (package / "build.rs").exists():
            paths.append(package / "build.rs")
    return inventory(paths)


def read(path):
    if not path.exists():
        return {}
    return json.loads(path.read_text())


def record(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, sort_keys=True, indent=2) + "\n")
    tmp.replace(path)


def module_files(module, folder=STATIC / "pkg"):
    return [folder / f"{module}.js", folder / f"{module}_bg.wasm"]


def render_assets(folder, templates=TEMPLATES):
    leaves = [p for module in MODULES for p in module_files(module, folder / "pkg")]
    leaves.extend([folder / "favicon.svg", *sorted((folder / "font").glob("*.woff2"))])
    versions = {"/" + p.relative_to(folder).as_posix(): sha(p)[:32] for p in leaves}
    for name in ENTRIES:
        template = templates / name
        raw = template.read_bytes()
        for path, digest in versions.items():
            raw = raw.replace(path.encode(), f"/assets/{digest}{path}".encode())
        versions["/" + name] = hashlib.sha256(raw).hexdigest()[:32]
        dest = folder / name
        if dest.is_symlink():
            sys.exit(f"invalid asset: {dest}")
        if not dest.is_file() or dest.read_bytes() != raw:
            with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as tmp:
                tmp.write(raw)
            temp = Path(tmp.name)
            temp.chmod(0o644)
            temp.replace(dest)


def check_web(dev=False):
    pkg = (DEV_STATIC if dev else STATIC) / "pkg"
    data = read(DEV_WEB if dev else WEB)
    if (not data or data.get("profile") != ("wasm-dev" if dev else "wasm-max")
            or data.get("sources") != sources("web")
            or data.get("recipe") != sha(Path(__file__))
            or not (pkg / "document-worker.js").is_file()):
        sys.exit("missing or stale web build; run just release or just wasm for development")
    for module in MODULES:
        if data.get(module, {}).get("outputs") != inventory(module_files(module, pkg)):
            sys.exit(f"invalid {module} assets; rebuild the client")


def snapshot():
    return {"server": sources("server"), "binary": sha(BINARY), "web": sha(WEB),
            "templates": inventory(files(TEMPLATES)),
            "static": inventory(files(STATIC)), "compression": sha(ROOT / "scripts/precompress.py")}


def verify():
    check_web()
    data = read(RELEASE)
    if not data or data.get("contents") != snapshot():
        sys.exit("release files or sources differ from the build manifest; run just release")
    for path in files(STATIC):
        if path.suffix in (".br", ".gz") and path.stat().st_mtime_ns < path.with_suffix("").stat().st_mtime_ns:
            sys.exit(f"stale compressed asset: {path}")
    for module in MODULES:
        for path in module_files(module):
            for suffix in (".br", ".gz"):
                if not Path(str(path) + suffix).is_file():
                    sys.exit(f"missing compressed asset: {path}{suffix}")
    print("verified server, sources, web modules and static files")


def compile_crates(kind, profile, options, packages, env, outputs):
    stamp = TARGET / f"forge-input-{profile}.json"
    inputs = sources(kind)
    last = read(stamp)
    old = last.get("sources", {})
    changed = {path for path in old.keys() | inputs.keys() if old.get(path) != inputs.get(path)}
    modified = any(path.is_file() and sha(path) != last.get("outputs", {}).get(path.name)
                   for path in outputs)
    if modified or (old and changed):
        affected = []
        for entry in PACKAGES[kind]:
            if modified or "Cargo.toml" in changed or any(path.startswith(entry + "/") for path in changed):
                name = entry.split("/")[-1]
                affected.extend(["-p", name if entry.startswith("vendor/") else "forge-" + name])
        if affected:
            run("cargo", "clean", "--locked", "--profile", profile, *options, *affected, env=env)
    run("cargo", "build", "--locked", "--profile", profile, *options, *packages, env=env)
    if sources(kind) != inputs:
        sys.exit("source changed during compilation; repeat the build")
    record(stamp, {"sources": inputs, "outputs": {p.name: sha(p) for p in outputs}})
    return inputs


def sync_dev_assets():
    if DEV_STATIC.parent.is_symlink() or DEV_STATIC.is_symlink():
        sys.exit(f"invalid development asset directory: {DEV_STATIC}")
    DEV_STATIC.mkdir(parents=True, exist_ok=True)
    generated = {p for module in MODULES for p in module_files(module)}
    generated.update(STATIC / name for name in ENTRIES)
    sources = [p for p in files(STATIC) if p not in generated and p.suffix not in (".br", ".gz")]
    expected = {p.relative_to(STATIC) for p in generated.union(sources)}
    for dest in files(DEV_STATIC):
        if dest.is_symlink() or not dest.is_file() or dest.stat().st_nlink != 1:
            sys.exit(f"invalid development asset: {dest}")
        name = dest.relative_to(DEV_STATIC)
        if name.suffix in (".br", ".gz"):
            name = name.with_suffix("")
        if name not in expected:
            dest.unlink()
    for src in sources:
        if src.is_symlink() or not src.is_file():
            sys.exit(f"invalid static asset: {src}")
        dest = DEV_STATIC / src.relative_to(STATIC)
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dest)


def build_web(dev):
    profile = "wasm-dev" if dev else "wasm-max"
    simd = os.getenv("FORGE_SIMD", "0") == "1"
    env = os.environ.copy()
    if simd:
        env["CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS"] = "-C target-feature=+simd128"
    target = TARGET / "wasm"
    options = ["--target-dir", target, "--target", WASM]
    packages = ["-p", "forge-client", "-p", "forge-documents"]
    data = {"profile": profile, "recipe": sha(Path(__file__)), "simd": simd,
            "rustc": version("rustc", "-vV"), "bindgen": version("wasm-bindgen", "--version")}
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
    bindgen = next(p["version"] for p in lock["package"] if p["name"] == "wasm-bindgen")
    if data["bindgen"].split()[1] != bindgen:
        sys.exit(f"install wasm-bindgen-cli {bindgen} to match Cargo.lock")
    flags = ["--enable-bulk-memory", "--enable-reference-types", "--enable-sign-ext",
             "--enable-nontrapping-float-to-int", "--enable-multivalue", "--enable-mutable-globals",
             "--strip-debug", "--strip-producers"]
    if simd:
        flags.append("--enable-simd")
    if not dev:
        data["binaryen"] = version("wasm-opt", "--version")
        data["opt_flags"] = ["-O3", *flags]
    manifest = DEV_WEB if dev else WEB
    previous = read(manifest)
    reusable = all(previous.get(k) == v for k, v in data.items())
    modules = [target / WASM / profile / f"{name}.wasm" for name in MODULES]
    data["sources"] = compile_crates("web", profile, options, packages, env, modules)
    pkg = (DEV_STATIC if dev else STATIC) / "pkg"
    if dev:
        sync_dev_assets()
    pkg.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=TARGET) as tmp:
        stage = Path(tmp)
        for module, raw in zip(MODULES, modules):
            cached = previous.get(module, {})
            outputs = module_files(module, pkg)
            source = sha(raw)
            if (reusable and cached.get("input") == source and all(p.is_file() for p in outputs)
                    and cached.get("outputs") == inventory(outputs)):
                data[module] = cached
                print(f"{module}: verified cached JS and WASM")
                continue
            run("wasm-bindgen", raw, "--target", "web", "--no-typescript", "--out-dir", stage)
            js, wasm = module_files(module, stage)
            if not dev:
                optimized = stage / "optimized.wasm"
                run("wasm-opt", wasm, *data["opt_flags"], "-o", optimized)
                optimized.replace(wasm)
            with wasm.open("rb") as binary:
                if not js.stat().st_size or binary.read(8) != b"\0asm\x01\0\0\0":
                    sys.exit(f"invalid {module} output")
            data[module] = {"input": source, "outputs": {
                dest.relative_to(ROOT).as_posix(): sha(src)
                for src, dest in zip((js, wasm), outputs)}}
        for path in stage.iterdir():
            path.replace(pkg / path.name)
    render_assets(pkg.parent)
    record(manifest, data)
    check_web(dev)


def build_server():
    env = os.environ.copy()
    cpu = env.get("FORGE_TARGET_CPU", "")
    if cpu:
        env["RUSTFLAGS"] = f"-C target-cpu={cpu}"
    if env.get("FORGE_PANIC_ABORT") == "0":
        env["CARGO_PROFILE_RELEASE_PANIC"] = "unwind"
    return compile_crates("server", "release", ["--target-dir", TARGET],
                          ["-p", "forge-server", "--bin", "forge"], env, [BINARY])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    for arg in ("client", "server", "dev", "verify", "compress"):
        mode.add_argument("--" + arg, action="store_true")
    args = parser.parse_args()
    if args.verify:
        verify()
        return
    TARGET.mkdir(exist_ok=True)
    lock = os.open(TARGET, os.O_RDONLY)
    fcntl.flock(lock, fcntl.LOCK_EX)
    if args.compress:
        render_assets(STATIC)
        run(sys.executable, "-B", "scripts/precompress.py")
        return
    if args.server:
        check_web()
        render_assets(STATIC)
    else:
        build_web(args.dev)
    if args.dev:
        run(sys.executable, "-B", "scripts/precompress.py", "--fast")
        return
    web = sha(WEB)
    plain = inventory(p for p in files(STATIC) if p.suffix not in (".br", ".gz"))
    run(sys.executable, "-B", "scripts/precompress.py")
    assets = inventory(files(STATIC))
    if {k: v for k, v in assets.items() if not k.endswith((".br", ".gz"))} != plain:
        sys.exit("static files changed during compression; repeat the build")
    if not args.client:
        inputs = build_server()
        contents = snapshot()
        if contents["server"] != inputs or contents["web"] != web or contents["static"] != assets:
            sys.exit("build inputs changed; repeat the build")
        check_web()
        record(RELEASE, {"contents": contents, "rustc": version("rustc", "-vV"),
                         "cpu": os.getenv("FORGE_TARGET_CPU") or "generic"})
        verify()
        print(f"server: {BINARY.stat().st_size} bytes")
    run(sys.executable, "scripts/weigh-assets.py")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"build failed: {exc}")
