#!/bin/sh
# Build a release tarball: dist/echest-<ver>-<arch>-linux.tar.gz (+ .sha256)
set -eu
cd "$(dirname "$0")/.."
VER=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
ARCH=$(uname -m)
OUT="dist/echest-${VER}-${ARCH}-linux"
cargo build --release --locked
rm -rf "$OUT" "$OUT.tar.gz" "$OUT.tar.gz.sha256"
mkdir -p "$OUT"
cp target/release/echest LICENSE README.md "$OUT/"
mkdir -p "$OUT/contrib" "$OUT/docs"
cp contrib/echest.service "$OUT/contrib/"
cp docs/install.md "$OUT/docs/"
# Deterministic tar: sorted names, epoch mtimes, zero owners. These flags are
# GNU tar (Linux, or gtar on macOS); BSD tar does not support them.
tar --sort=name --mtime='1970-01-01 00:00:00 UTC' --owner=0 --group=0 --numeric-owner \
    -czf "$OUT.tar.gz" -C dist "$(basename "$OUT")"
# BSD/macOS ships shasum, not sha256sum.
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1"; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1"; }
else
    echo "error: need sha256sum or shasum to checksum the tarball" >&2
    exit 1
fi
(cd dist && sha256 "$(basename "$OUT").tar.gz" > "$(basename "$OUT").tar.gz.sha256")
echo "built $OUT.tar.gz"
cat "$OUT.tar.gz.sha256"
