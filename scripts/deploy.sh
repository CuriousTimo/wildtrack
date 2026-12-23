#!/usr/bin/env bash
# Copy the source to the Pi and build it there. Run ON THE MAC:
#   scripts/deploy.sh user@pi-host
# The binary ends up in ~/wildtrack/target/release/wildtrack on the Pi and is
# linked as ~/.local/bin/wildtrack.
set -euo pipefail

HOST="${1:?usage: scripts/deploy.sh user@pi-host}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "==> Syncing source to $HOST:~/wildtrack"
rsync -az --delete --exclude target --exclude .git "$ROOT/" "$HOST:wildtrack/"

echo "==> Building on the Pi (first build takes a while)"
ssh "$HOST" 'source "$HOME/.cargo/env" && cd ~/wildtrack && cargo build --release \
    && mkdir -p ~/.local/bin && ln -sf ~/wildtrack/target/release/wildtrack ~/.local/bin/wildtrack \
    && ~/.local/bin/wildtrack --version'
