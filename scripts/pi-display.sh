#!/usr/bin/env bash
# The 3.5" SPI touch screen (480x320, "3.5inch RPi Display", ILI9486 with an
# XPT2046 touch controller) on pins 1-26 of the Orange Pi CM4 Base Board.
# Run ON THE PI with sudo:
#
#   sudo ./pi-display.sh install [--rotate 90] [--speed 16]
#                                                turn it on: 0, 90, 180 or 270
#                                                degrees; SPI clock in MHz, 8 to 48
#   sudo ./pi-display.sh status                  what the kernel sees
#   sudo ./pi-display.sh remove                  turn it off again
#   sudo ./pi-display.sh gui on                  show Wildtrack on it (the service of pi-service.sh)
#   sudo ./pi-display.sh gui off                 back to the text console
#
# `install` and `remove` take effect after a reboot; `gui` restarts Wildtrack,
# so not during a take. `install` and `remove` only add or remove a
# device tree overlay (user_overlays in /boot/orangepiEnv.txt); the first
# install keeps a copy of that file as orangepiEnv.txt.before-display. Do not
# use the LCD-show scripts sold with these screens: they are for a Raspberry Pi.
set -euo pipefail

NAME=wildtrack-lcd35
BOOT="${WILDTRACK_BOOT:-/boot}" # another folder is for testing only
ENV_FILE="$BOOT/orangepiEnv.txt"
DTBO="$BOOT/overlay-user/$NAME.dtbo"

die() { echo "pi-display: $*" >&2; exit 1; }

need_root() {
    [[ $EUID -eq 0 || "$BOOT" != /boot ]] || die "run with sudo"
    [[ -f "$ENV_FILE" ]] || die "no $ENV_FILE: this is for the Orange Pi image"
}

# Rewrite user_overlays without our overlay, plus "$1" if given.
set_overlays() {
    local list="" word tmp="$ENV_FILE.new"
    for word in $(sed -n 's/^user_overlays=//p' "$ENV_FILE"); do
        [[ "$word" == "$NAME" ]] || list+="$word "
    done
    list="${list}${1:-}"
    list="${list% }"
    # awk 1 also ends the last line, in case the file did not.
    { grep -v '^user_overlays=' "$ENV_FILE" | awk 1; [[ -z "$list" ]] || echo "user_overlays=$list"; } >"$tmp"
    grep -q '^rootdev=' "$tmp" || { rm -f "$tmp"; die "$ENV_FILE has no rootdev; left as it was"; }
    sync "$tmp"
    mv "$tmp" "$ENV_FILE"
    sync
}

overlay_source() {
    cat <<EOF
/dts-v1/;
/plugin/;
/ {
	fragment@0 {
		target = <&pinctrl>;
		__overlay__ {
			wildtrack-lcd {
				/* D/C on pin 18, reset on pin 22 */
				wt_lcd_pins: wt-lcd-pins {
					rockchip,pins = <4 1 0 &pcfg_pull_none>, <4 4 0 &pcfg_pull_none>;
				};
				/* touch interrupt on pin 11 */
				wt_touch_irq: wt-touch-irq {
					rockchip,pins = <3 22 0 &pcfg_pull_up>;
				};
			};
		};
	};
	fragment@1 {
		target = <&spi3>;
		__overlay__ {
			#address-cells = <1>;
			#size-cells = <0>;
			status = "okay";
			pinctrl-names = "default";
			pinctrl-0 = <&spi3m0_cs0 &spi3m0_cs1 &spi3m0_pins>;
			display@0 {
				compatible = "ilitek,ili9486";
				reg = <0>;
				pinctrl-names = "default";
				pinctrl-0 = <&wt_lcd_pins>;
				spi-max-frequency = <$(($2 * 1000000))>;
				rotate = <$1>;
				/* the driver sets register 0x36 again, without this
				   with red and blue swapped */
				bgr;
				fps = <50>;
				buswidth = <8>;
				regwidth = <16>;
				txbuflen = <32768>;
				dc-gpios = <&gpio4 1 0>;
				reset-gpios = <&gpio4 4 1>;
				debug = <0>;
				/* 0x1000000 | register, values; 0x2000000 | wait in ms */
				init = <0x10000b0 0x00
					0x1000011
					0x20000ff
					0x100003a 0x55
					0x1000036 0x28
					0x10000c2 0x44
					0x10000c5 0x00 0x00 0x00 0x00
					0x10000e0 0x0f 0x1f 0x1c 0x0c 0x0f 0x08 0x48 0x98 0x37 0x0a 0x13 0x04 0x11 0x0d 0x00
					0x10000e1 0x0f 0x32 0x2e 0x0b 0x0d 0x05 0x47 0x75 0x37 0x06 0x10 0x03 0x24 0x20 0x00
					0x10000e2 0x0f 0x32 0x2e 0x0b 0x0d 0x05 0x47 0x75 0x37 0x06 0x10 0x03 0x24 0x20 0x00
					0x1000011
					0x1000029>;
			};
			touch@1 {
				compatible = "ti,ads7846";
				reg = <1>;
				pinctrl-names = "default";
				pinctrl-0 = <&wt_touch_irq>;
				spi-max-frequency = <2000000>;
				interrupt-parent = <&gpio3>;
				interrupts = <22 2>;
				pendown-gpio = <&gpio3 22 1>;
				vcc-supply = <&vcc_3v3>;
				ti,x-plate-ohms = /bits/ 16 <60>;
				ti,pressure-max = /bits/ 16 <255>;
			};
		};
	};
};
EOF
}

install() {
    local rotate=90 speed=16 work base found=""
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --rotate) rotate="${2:?--rotate needs 0, 90, 180 or 270}"; shift 2 ;;
            --speed) speed="${2:?--speed needs a number of MHz}"; shift 2 ;;
            *) die "unknown option $1" ;;
        esac
    done
    [[ "$speed" =~ ^[1-9][0-9]?$ ]] && ((speed >= 8 && speed <= 48)) || die "--speed is 8 to 48 (MHz)"
    [[ "$rotate" =~ ^(0|90|180|270)$ ]] || die "--rotate is 0, 90, 180 or 270"
    need_root
    work="$(mktemp -d)"
    # shellcheck disable=SC2064
    trap "rm -rf '$work'" EXIT
    overlay_source "$rotate" "$speed" >"$work/lcd.dts"
    dtc -q -@ -I dts -O dtb -o "$work/lcd.dtbo" "$work/lcd.dts"
    # Try it on this board's device trees before it goes anywhere near a boot.
    for base in /boot/dtb/rockchip/rk3566-orangepi-cm4*.dtb; do
        [[ -f "$base" ]] || continue
        fdtoverlay -i "$base" -o "$work/merged.dtb" "$work/lcd.dtbo" || die "the overlay does not fit $base"
        found=1
    done
    [[ -n "$found" ]] || die "no Orange Pi CM4 device tree in /boot/dtb/rockchip"
    mkdir -p "$BOOT/overlay-user"
    cp "$work/lcd.dtbo" "$DTBO"
    [[ -f "$ENV_FILE.before-display" ]] || cp "$ENV_FILE" "$ENV_FILE.before-display"
    set_overlays "$NAME"
    echo "Installed. It starts with the next boot: sudo reboot (not during a take)."
}

remove() {
    need_root
    set_overlays ""
    rm -f "$DTBO"
    echo "Removed. The screen is off from the next boot on."
}

# Wildtrack draws on the framebuffer itself, and the kernel's text console
# must let go of it. Only root can arrange that, and only once the screen's
# driver is there: a small service of its own does it early at every boot.
# Another one then shows the boot screen until the recorder runs.
CONSOLE_UNIT=/etc/systemd/system/wildtrack-display.service
SPLASH_UNIT=/etc/systemd/system/wildtrack-splash.service
DEFAULTS=/etc/default/wildtrack
POWER_RULE=/etc/polkit-1/rules.d/50-wildtrack-power.rules

# Lets the user the recorder runs as switch the machine off, for "Switch off"
# on the screen. Nothing else: no root, no other rights.
power_rule() {
    cat <<EOF
// Written by Wildtrack's pi-display.sh
polkit.addRule(function(action, subject) {
    if ((action.id == "org.freedesktop.login1.power-off" ||
         action.id == "org.freedesktop.login1.power-off-multiple-sessions") &&
        subject.user == "$1") {
        return polkit.Result.YES;
    }
});
EOF
}

console_unit() {
    cat <<'EOF'
[Unit]
Description=Free the SPI touch screen from the text console for Wildtrack
# Early, next to everything else: nothing waits for it.
DefaultDependencies=no
Conflicts=shutdown.target
Before=shutdown.target

[Service]
Type=oneshot
RemainAfterExit=yes
TimeoutStartSec=90
ExecStart=/bin/sh -c 'i=0; while [ $$i -lt 1500 ]; do if grep -qs fb_ili9486 /sys/class/graphics/fb*/name; then for v in /sys/class/vtconsole/vtcon*; do read -r n <$$v/name; read -r b <$$v/bind; case "$$n $$b" in *"frame buffer"*1) echo 0 >$$v/bind; exit 0;; esac; done; fi; i=$$((i+1)); sleep 0.04; done; echo "no text console on a fb_ili9486 screen"; exit 1'
ExecStop=/bin/sh -c 'if [ "$$(systemctl is-system-running)" = stopping ]; then exit 0; fi; for v in /sys/class/vtconsole/vtcon*; do if grep -q "frame buffer" $$v/name; then echo 1 >$$v/bind; fi; done'

[Install]
WantedBy=sysinit.target
EOF
}

# $1: user, $2: the wildtrack binary
splash_unit() {
    cat <<EOF
[Unit]
Description=Wildtrack boot screen
DefaultDependencies=no
After=wildtrack-display.service
Conflicts=shutdown.target
Before=shutdown.target

[Service]
User=$1
ExecStart=$2 splash

[Install]
WantedBy=sysinit.target
EOF
}

gui() {
    [[ $EUID -eq 0 ]] || die "run with sudo"
    [[ "$1" == on || "$1" == off ]] || die "gui on, or gui off"
    [[ -f "$DEFAULTS" ]] || die "no $DEFAULTS: install the service first (pi-service.sh)"
    grep -q '^WILDTRACK_ARGS=".*"$' "$DEFAULTS" || die "no WILDTRACK_ARGS=\"...\" line in $DEFAULTS"
    sed -i -E '/^WILDTRACK_ARGS=/{s/ ?--panel//;s/=" /="/}' "$DEFAULTS"
    if [[ "$1" == on ]]; then
        sed -i -E '/^WILDTRACK_ARGS=/{s/"$/ --panel"/;s/=" /="/}' "$DEFAULTS"
        local user bin
        bin="$(systemctl cat wildtrack.service | sed -n 's/^ExecStart=\([^ ]*\) .*/\1/p')"
        [[ -x "$bin" ]] || die "wildtrack.service has no program"
        user="$(systemctl show -p User --value wildtrack.service)"
        [[ "$user" =~ ^[a-z_][a-z0-9_-]*$ ]] || die "wildtrack.service has no user"
        if [[ -d "${POWER_RULE%/*}" ]]; then
            power_rule "$user" >"$POWER_RULE"
            chmod 644 "$POWER_RULE"
        else
            echo "No polkit here: \"Switch off\" on the screen will not work."
        fi
        console_unit >"$CONSOLE_UNIT"
        splash_unit "$user" "$bin" >"$SPLASH_UNIT"
        systemctl daemon-reload
        # `reenable`: an earlier version hung it on another target.
        systemctl reenable wildtrack-display.service wildtrack-splash.service
        systemctl restart wildtrack-display.service
        systemctl restart wildtrack.service
        echo "Wildtrack is on the touch screen. The first touch starts the calibration."
    else
        systemctl restart wildtrack.service
        systemctl disable --now wildtrack-splash.service wildtrack-display.service 2>/dev/null || true
        rm -f "$CONSOLE_UNIT" "$SPLASH_UNIT" "$POWER_RULE"
        systemctl daemon-reload
        echo "The text console is back on the screen."
    fi
}

status() {
    grep '^user_overlays=' "$ENV_FILE" || echo "no user overlays in $ENV_FILE"
    echo "Framebuffers:"; cat /proc/fb
    echo "Touch:"; grep -i 'ADS7846' /proc/bus/input/devices || echo "not found"
    echo "Kernel:"; dmesg 2>/dev/null | grep -iE 'ili9486|fbtft|ads7846|spi3|fe640000' || echo "no messages (use sudo)"
}

case "${1:-}" in
    install) shift; install "$@" ;;
    status) status ;;
    remove) remove ;;
    gui) gui "${2:-}" ;;
    *) sed -n '2,17p' "$0"; exit 1 ;;
esac
