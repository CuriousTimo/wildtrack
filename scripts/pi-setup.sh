#!/usr/bin/env bash
# One-time setup of the Orange Pi for Wildtrack. Run ON THE PI as your normal
# user (not root); it uses sudo where needed. Safe to run again.
set -euo pipefail

if [[ $EUID -eq 0 ]]; then
    echo "Run this as your normal user, not root (it calls sudo itself)." >&2
    exit 1
fi
USER_NAME="$(id -un)"

echo "==> Packages (build tools, ALSA, BlueZ, USB, tmux)"
sudo apt-get update
sudo apt-get install -y \
    build-essential pkg-config git curl rsync tmux \
    libasound2-dev alsa-utils \
    libdbus-1-dev bluez \
    libudev-dev usbutils

echo "==> Rust toolchain"
# rustup, not just any cargo: a distribution's own cargo cannot update itself.
if ! command -v rustup >/dev/null 2>&1 && [[ ! -x "$HOME/.cargo/bin/rustup" ]]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
if [[ -f "$HOME/.cargo/env" ]]; then
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
fi
rustup update stable

echo "==> USB access to the DJI receiver (udev rule)"
sudo tee /etc/udev/rules.d/60-dji-mic.rules >/dev/null <<'RULE'
# DJI wireless microphone receivers: non-root USB access for Wildtrack
SUBSYSTEM=="usb", ATTRS{idVendor}=="2ca3", ATTRS{idProduct}=="4011", MODE="0660", GROUP="plugdev", TAG+="uaccess"
RULE
sudo udevadm control --reload-rules
sudo udevadm trigger

echo "==> Real-time audio rights"
sudo tee /etc/security/limits.d/95-wildtrack-audio.conf >/dev/null <<'LIMITS'
# Real-time scheduling for Wildtrack's audio thread
@audio   -  rtprio   95
@audio   -  memlock  unlimited
LIMITS
# With CONFIG_RT_GROUP_SCHED (the Rockchip kernels have it) a process in a
# cgroup with the cpu controller on (any systemd service, any login) gets no
# real-time budget, and SCHED_FIFO is refused despite the limit above. Turning
# the real-time bandwidth limit off lifts that.
sudo tee /etc/sysctl.d/90-wildtrack-rt.conf >/dev/null <<'SYSCTL'
# Real-time scheduling for Wildtrack's audio threads inside cgroups
kernel.sched_rt_runtime_us = -1
SYSCTL
sudo sysctl -q -p /etc/sysctl.d/90-wildtrack-rt.conf
for group in audio plugdev bluetooth; do
    if getent group "$group" >/dev/null; then
        sudo usermod -aG "$group" "$USER_NAME"
    fi
done

echo "==> Mount point for the microSD card (recordings never go to the eMMC)"
# Only the empty folder: until the card is mounted here, Wildtrack shows the
# destination as `not mounted` and records nothing to it.
sudo mkdir -p /media/sd

echo
echo "Done. Log out and back in (or reboot) so the new groups and limits apply."
echo "Then check:  ulimit -r   (should print 95)   and   groups   (audio, plugdev, bluetooth)"
