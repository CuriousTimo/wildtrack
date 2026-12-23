#!/usr/bin/env bash
# Wildtrack as a system service: it starts at boot, without a screen, and is
# steered from the web GUI. Run ON THE PI with sudo, as the user it runs as:
#
#   sudo ./pi-service.sh install --pin 2468   install, enable and start it
#   sudo ./pi-service.sh status               is it running? last messages
#   sudo ./pi-service.sh remove               stop and remove it
#
# Options for `install` (kept in /etc/default/wildtrack, readable by root only):
#   --pin DIGITS      PIN of the web GUI, 4 to 12 digits (required the first time)
#   --web ADDR:PORT   where the web GUI listens [0.0.0.0:8080; 192.168.4.1:8080
#                     puts it on the recorder's own wifi only]
#   --bin PATH        the wildtrack binary [~/.local/bin/wildtrack of the user]
#   -- ARGS...        further options for wildtrack, e.g. -- --ble
#
# Everything else comes from the settings file of that user
# (~/.config/wildtrack/config.toml), which the web GUI writes.
set -euo pipefail

UNIT=/etc/systemd/system/wildtrack.service
DEFAULTS=/etc/default/wildtrack

die() { echo "pi-service: $*" >&2; exit 1; }

[[ $EUID -eq 0 ]] || die "run with sudo"
RUN_AS="${SUDO_USER:-}"
[[ -n "$RUN_AS" && "$RUN_AS" != root ]] || die "run with sudo from the user the recorder runs as"
HOME_DIR="$(getent passwd "$RUN_AS" | cut -d: -f6)"

install() {
    local pin="" web="" bin="$HOME_DIR/.local/bin/wildtrack" args=""
    if [[ -f "$DEFAULTS" ]]; then
        # shellcheck source=/dev/null
        source "$DEFAULTS"
        pin="${WILDTRACK_WEB_PIN:-}" web="${WILDTRACK_WEB:-}" args="${WILDTRACK_ARGS:-}"
    fi
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --pin) pin="${2:?--pin needs digits}"; shift 2 ;;
            --web) web="${2:?--web needs ADDR:PORT}"; shift 2 ;;
            --bin) bin="${2:?--bin needs a path}"; shift 2 ;;
            --) shift; args="$*"; break ;;
            *) die "unknown option $1" ;;
        esac
    done
    [[ "$pin" =~ ^[0-9]{4,12}$ ]] || die "give --pin with 4 to 12 digits"
    [[ -x "$bin" ]] || die "no wildtrack binary at $bin (use --bin)"
    web="${web:-0.0.0.0:8080}"

    umask 077
    cat >"$DEFAULTS" <<EOF
# Read by wildtrack.service. Change, then: sudo systemctl restart wildtrack
WILDTRACK_WEB=$web
WILDTRACK_WEB_PIN=$pin
WILDTRACK_ARGS="$args"
EOF
    umask 022
    cat >"$UNIT" <<EOF
[Unit]
Description=Wildtrack field recorder
After=sound.target bluetooth.target network-online.target
Wants=network-online.target

[Service]
User=$RUN_AS
EnvironmentFile=$DEFAULTS
ExecStart=$bin --headless --web \${WILDTRACK_WEB} --web-pin \${WILDTRACK_WEB_PIN} \$WILDTRACK_ARGS
# SIGTERM ends a running take cleanly; give the files time to be finished.
KillSignal=SIGTERM
TimeoutStopSec=30
Restart=on-failure
RestartSec=5
# Real-time priority for the audio threads (they ask for 70).
LimitRTPRIO=95

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable wildtrack.service
    systemctl restart wildtrack.service
    sleep 2
    systemctl --no-pager --lines=5 status wildtrack.service || true
    echo
    echo "Web GUI on $web, PIN in $DEFAULTS. Events: ~$RUN_AS/.local/state/wildtrack/events.log"
}

remove() {
    systemctl disable --now wildtrack.service 2>/dev/null || true
    rm -f "$UNIT"
    systemctl daemon-reload
    echo "Removed the service; $DEFAULTS is kept (delete it by hand if you want)."
}

case "${1:-}" in
    install) shift; install "$@" ;;
    status) systemctl --no-pager --lines=20 status wildtrack.service ;;
    remove) remove ;;
    *) sed -n '2,17p' "$0"; exit 1 ;;
esac
