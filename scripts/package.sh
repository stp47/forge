#!/usr/bin/env bash
set -euo pipefail
umask 022
cd "$(dirname "$(readlink -f "$0")")/.."

version=$(python3 -I -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
tag=v$version
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ || $# != 1 || ${1:-} != "$tag" ]]; then
  echo "Expected the stable workspace tag $tag" >&2
  exit 1
fi
[[ $(uname -sm) == "Linux x86_64" ]] || { echo "Expected Linux amd64" >&2; exit 1; }
git diff --quiet HEAD -- || { echo "Package a clean checkout" >&2; exit 1; }
exec 9<target
flock -w 120 9
python3 -I -B scripts/build.py --verify
python3 -I -c 'import json, sys; sys.exit(0 if json.load(open("target/forge-release.json"))["cpu"] == "generic" else "Use the generic CPU profile")'
name=forge-$tag-linux-x86_64-gnu
out=$PWD/target/dist
mkdir -p "$out"
stage=$(mktemp -d "$out/.package.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
root=$stage/$name
mkdir "$root"
git archive HEAD -- Cargo.toml Cargo.lock crates vendor static scripts docs deploy justfile \
  .env.example README.md SECURITY.md LICENSE THIRD-PARTY.md | tar -xf - -C "$root"
mkdir -p "$root/target/release"
install -m 755 target/release/forge "$root/target/release/forge"
cp target/forge-{release,web-assets}.json "$root/target/"
mkdir -p "$root/static/pkg"
cp static/{index.html,app.css,boot.js} "$root/static/"
cp static/pkg/document-worker.js static/pkg/forge_{client,documents}{.js,_bg.wasm} "$root/static/pkg/"
find static -type f \( -name '*.gz' -o -name '*.br' \) -exec cp --parents -t "$root" -- {} +
find "$root/deploy" "$root/static" -type f -exec chmod 0644 {} +
archive=$name.tar.gz
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$(git log -1 --format=%ct)" \
  -C "$stage" -cf - "$name" | gzip -n >"$stage/$archive"
mkdir "$stage/check"
tar -xzf "$stage/$archive" -C "$stage/check"
python3 -I -B "$stage/check/$name/scripts/build.py" --verify
(cd "$stage" && sha256sum "$archive" >"$archive.sha256")
mv "$stage/$archive" "$stage/$archive.sha256" "$out/"
echo "$out/$archive"
