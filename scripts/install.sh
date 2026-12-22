#!/bin/sh
# Install echest and enable its systemd user service (autostart at login).
# Idempotent: safe to re-run after `git pull` to update binary + unit.
set -eu
cd "$(dirname "$0")/.."

command -v cargo >/dev/null || { echo "error: cargo not found" >&2; exit 1; }
command -v systemctl >/dev/null || { echo "error: systemctl not found" >&2; exit 1; }

cargo build --release --locked

# Install the freshly built binary into cargo's bin dir. Using `cargo build`
# plus an explicit install (instead of `cargo install`) reuses target/release
# artifacts instead of rebuilding into cargo-install's private target dir.
BIN_DIR="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$BIN_DIR"
install -Dm755 target/release/echest "$BIN_DIR/echest"

# Resolve the installed binary. Prefer what is actually on PATH; fall back to
# the path we just installed to when the bin dir is not on PATH yet.
ECHEST_BIN=$(command -v echest 2>/dev/null || true)
if [ -z "$ECHEST_BIN" ]; then
    ECHEST_BIN="$BIN_DIR/echest"
fi

UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
mkdir -p "$UNIT_DIR"
# The unit's ReadWritePaths= entry must exist before the service starts.
mkdir -p "$HOME/.local/share/echest"
cp contrib/echest.service "$UNIT_DIR/echest.service"

# The shipped unit hardcodes %h/.cargo/bin/echest; point ExecStart at the real
# install path. Escape sed replacement metacharacters in the path.
ECHEST_SED=$(printf '%s\n' "$ECHEST_BIN" | sed 's/[\\&|]/\\&/g')
sed -i "s|^ExecStart=%h/.cargo/bin/echest|ExecStart=${ECHEST_SED}|" "$UNIT_DIR/echest.service"

systemctl --user daemon-reload
systemctl --user enable --now echest
# `enable --now` does not restart an already-running unit, so a re-run after
# updating would leave the old binary/unit running. Restart unconditionally.
systemctl --user restart echest

echo "echest installed and enabled:"
systemctl --user --no-pager status echest | head -n 20 || true
# The recorder creates its DB on startup; give it a moment before probing.
ready=0
for _ in 1 2 3 4 5; do
    if "$ECHEST_BIN" status; then
        ready=1
        break
    fi
    sleep 1
done
if [ "$ready" -eq 0 ]; then
    echo "error: '$ECHEST_BIN status' did not succeed after 5 attempts." >&2
    echo "Check 'systemctl --user status echest' and 'journalctl --user -u echest'." >&2
    exit 1
fi
