#!/bin/sh
# Install echest and enable its systemd user service (autostart at login).
# Idempotent: safe to re-run after `git pull` to update binary + unit.
set -eu
cd "$(dirname "$0")/.."

command -v cargo >/dev/null || { echo "error: cargo not found" >&2; exit 1; }
command -v systemctl >/dev/null || { echo "error: systemctl not found" >&2; exit 1; }

cargo install --path .

UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
mkdir -p "$UNIT_DIR"
cp contrib/echest.service "$UNIT_DIR/echest.service"

systemctl --user daemon-reload
systemctl --user enable --now echest
# `enable --now` does not restart an already-running unit, so a re-run after
# updating would leave the old binary/unit running. Restart unconditionally.
systemctl --user restart echest

echo "echest installed and enabled:"
systemctl --user --no-pager status echest | head -n 20 || true
# The recorder creates its DB on startup; give it a moment before probing.
for _ in 1 2 3 4 5; do
    "$HOME/.cargo/bin/echest" status && break
    sleep 1
done
