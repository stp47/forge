#!/usr/bin/env python3
"""Generate and validate gzip and Brotli variants for static files."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / "target/forge-compression.json"
SUFFIXES = {".html", ".css", ".js", ".wasm", ".svg", ".json"}


def store(path, data):
    tmp = tempfile.NamedTemporaryFile(dir=path.parent, delete=False)
    staging = Path(tmp.name)
    try:
        with tmp:
            tmp.write(data)
        staging.chmod(0o644)
        staging.replace(path)
    finally:
        staging.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fast", action="store_true", help="Compress the development build")
    fast = parser.parse_args().fast
    try:
        import brotli
        if not fast:
            import zopfli.gzip
    except ImportError:
        sys.exit("Install python3-brotli and (for release) python3-zopfli")

    static = ROOT / ("target/forge-dev/static" if fast else "static")
    previous = None
    if not fast:
        try:
            previous = json.loads(CACHE.read_bytes())
        except (FileNotFoundError, ValueError):
            previous = {}
        if not isinstance(previous, dict):
            previous = {}
    verified = {}

    def gzipped(data):
        if fast:
            return gzip.compress(data, compresslevel=3, mtime=0)
        return zopfli.gzip.compress(data, numiterations=5)

    def brotli_compress(data):
        return brotli.compress(data, quality=4 if fast else 11, lgwin=24)

    def pack(path, raw, suffix, compress, unpack, errors):
        twin = path.with_name(path.name + suffix)
        key = twin.relative_to(static).as_posix()
        if twin.is_symlink():
            sys.exit(f"invalid compressed asset: {twin}")
        cached = False
        if twin.is_file() and twin.stat().st_size < len(raw):
            blob = twin.read_bytes()
            digest = hashlib.sha256(blob).hexdigest() if previous is not None else None
            if previous is None or previous.get(key) == digest:
                try:
                    cached = unpack(blob) == raw
                except errors:
                    pass
        if not cached:
            blob = compress(raw)
            if len(blob) >= len(raw):
                twin.unlink(missing_ok=True)
                return None
            if unpack(blob) != raw:
                sys.exit(f"{twin.name} does not decode to {path.name}")
            store(twin, blob)
            if previous is not None:
                digest = hashlib.sha256(blob).hexdigest()
        stamp = path.stat().st_mtime_ns
        if twin.stat().st_mtime_ns < stamp:
            os.utime(twin, ns=(stamp, stamp))
        if previous is not None:
            verified[key] = digest
        return len(blob)

    codecs = [(".gz", gzipped, gzip.decompress, (OSError, EOFError, zlib.error)),
              (".br", brotli_compress, brotli.decompress, brotli.error)]
    rows = []
    for path in sorted(static.rglob("*")):
        if path.is_symlink():
            sys.exit(f"unexpected symlink: {path}")
        if path.suffix not in SUFFIXES or static / "font" in path.parents or not path.is_file():
            continue
        raw = path.read_bytes()
        sizes = [pack(path, raw, *codec) for codec in codecs]
        rows.append((path.relative_to(static).as_posix(), len(raw), *sizes))
    if not rows:
        sys.exit(f"no assets to compress in {static}")
    if not fast:
        CACHE.parent.mkdir(exist_ok=True)
        store(CACHE, json.dumps(verified, sort_keys=True).encode())

    width = max(len(row[0]) for row in rows)
    for name, raw, gz, br in rows:
        print(f"  {name:{width}} {raw:9d} -> gz {gz or '-':>9}  br {br or '-':>9}")
    print(f"precompress: {sum(bool(r[2]) for r in rows)} gzip and {sum(bool(r[3]) for r in rows)} Brotli variants")


if __name__ == "__main__":
    main()
