#!/usr/bin/env python3
import argparse
from pathlib import Path

parser = argparse.ArgumentParser(description="Report best-case compressed transfer sizes by asset group.")
parser.add_argument("root", nargs="?", type=Path, default=Path(__file__).resolve().parents[1] / "static")
root = parser.parse_args().root
startup = documents = fonts = 0
for path in sorted(root.rglob("*")):
    if not path.is_file() or path.suffix in {".gz", ".br"}:
        continue
    source = path.stat()
    plain = source.st_size
    packed = plain
    for extension in (".br", ".gz"):
        twin = path.with_name(path.name + extension)
        if twin.is_file() and (encoded := twin.stat()).st_mtime_ns >= source.st_mtime_ns:
            packed = min(packed, encoded.st_size)
    if "font" in path.relative_to(root).parts:
        fonts += packed
    elif path.name.startswith(("document-worker.", "forge_documents")):
        documents += packed
    else:
        startup += packed
    print(f"  {path.relative_to(root).as_posix():36} {plain:9d} -> {packed:9d}")
if not startup:
    parser.error(f"no startup assets in {root}")
print(f"  {'startup (empty session)':36} {'':>9}    {startup:9d} bytes")
print(f"  {'document worker (on demand)':36} {'':>9}    {documents:9d} bytes")
print(f"  {'bundled fonts (woff2)':36} {'':>9}    {fonts:9d} bytes")
print(f"  {'all assets':36} {'':>9}    {startup + documents + fonts:9d} bytes")
