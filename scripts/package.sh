#!/bin/sh
# Build a reproducible release tarball: dist/blackbox-<ver>-x86_64-linux.tar.gz (+ .sha256)
set -eu
cd "$(dirname "$0")/.."
VER=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
OUT="dist/blackbox-${VER}-x86_64-linux"
cargo build --release --locked
rm -rf "$OUT" "$OUT.tar.gz" "$OUT.tar.gz.sha256"
mkdir -p "$OUT"
cp target/release/blackbox LICENSE README.md CHANGELOG.md PROJECT_SPEC.md "$OUT/"
# Deterministic tar: sorted names, epoch mtimes, zero owners.
tar --sort=name --mtime='1970-01-01 00:00:00 UTC' --owner=0 --group=0 --numeric-owner \
    -czf "$OUT.tar.gz" -C dist "$(basename "$OUT")"
(cd dist && sha256sum "$(basename "$OUT").tar.gz" > "$(basename "$OUT").tar.gz.sha256")
echo "built $OUT.tar.gz"
cat "$OUT.tar.gz.sha256"
