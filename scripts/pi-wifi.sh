#!/usr/bin/env bash
# The recorder's own wifi (access point). Run ON THE PI with sudo:
#
#   sudo ./pi-wifi.sh check               can this board do it? changes nothing
#   sudo ./pi-wifi.sh on --country NL     start it, now and at every boot
#   sudo ./pi-wifi.sh status              name, password, address, who is on it
#   sudo ./pi-wifi.sh off                 stop it; known wifi networks work again
#
# Options for `on` (country, name and password are kept for the next time):
#   --country XX      where you are; decides which 5 GHz channels are allowed
#   --ssid NAME       name of the network [Wildtrack]
#   --password TEXT   8 to 63 characters [a random one, made once]
#   --band auto|5|2.4 [auto: 5 GHz, and 2.4 GHz when that does not start]
#   --interface NAME  [the first wifi interface]
#   --over-wifi       go on although you are logged in over wifi: that login ends
#
# There is one radio: while this wifi is on, the Pi is not on another one.
# Use the network cable for internet and for working on it.
set -euo pipefail

PROFILE=wildtrack-ap
PROFILE_FILE=/etc/NetworkManager/system-connections/$PROFILE.nmconnection
DHCP_FILE=/etc/NetworkManager/dnsmasq-shared.d/wildtrack-ap.conf
COUNTRY_UNIT=/etc/systemd/system/wildtrack-wifi-country.service
SWITCH_UNIT=wildtrack-wifi-switch
ADDRESS=192.168.4.1
# 5 GHz first: the DJI microphones and Bluetooth are on 2.4 GHz. These channels
# need no radar check, so they start at once. On 2.4 GHz, channel 11 stays
# clear of the three channels Bluetooth LE devices announce themselves on.
CHANNELS_5="a:36 a:44"
CHANNELS_24="bg:11 bg:6"

die() { echo "pi-wifi: $*" >&2; exit 1; }
say() { echo "==> $*"; }

wifi_interface() {
    nmcli -t -f DEVICE,TYPE device | awk -F: '$2 == "wifi" { print $1; exit }'
}

# The name of the connection active on an interface, if any.
active_on() {
    nmcli -t -f UUID,DEVICE connection show --active | awk -F: -v d="$1" '$2 == d { print $1; exit }'
}

profile_value() { nmcli -s -g "$1" connection show "$PROFILE" 2>/dev/null || true; }

need_network_manager() {
    command -v nmcli >/dev/null || die "NetworkManager is not installed. This script needs an image that uses it (Orange Pi's Debian does)."
    systemctl is-active --quiet NetworkManager || die "NetworkManager is not running."
}

# Whether the login this was started from came in over SSH on this interface.
# sudo hides that, so it is read from the processes above this one. (Counting
# all SSH connections will not do: one whose other end is gone stays for long.)
ssh_over() {
    local pid=$$ server=""
    while [[ "$pid" -gt 1 && -z "$server" ]]; do
        # "client-address client-port server-address server-port"
        server="$(tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null | sed -n 's/^SSH_CONNECTION=//p' | cut -d' ' -f3)"
        pid="$(awk '/^PPid:/ { print $2 }' "/proc/$pid/status")"
    done
    [[ -n "$server" ]] && ip -o addr show dev "$1" | awk '{ sub("/.*", "", $4); print $4 }' | grep -qxF "$server"
}

# Prints what is wrong with using this interface as an access point.
problems() {
    local interface="$1" phy
    phy="$(cat "/sys/class/net/$interface/phy80211/name" 2>/dev/null || true)"
    if [[ -z "$phy" ]]; then
        echo "$interface has no wifi driver that Linux can query"
        return
    fi
    iw phy "$phy" info | sed -n '/Supported interface modes/,/Band/p' | grep -qE '^\s*\* AP$' ||
        echo "the wifi driver does not offer access point mode"
    if [[ "$(nmcli -g GENERAL.STATE device show "$interface")" == "10 "* ]]; then
        echo "NetworkManager does not manage $interface"
    fi
    if rfkill list wifi 2>/dev/null | grep -q 'blocked: yes'; then
        echo "wifi is switched off (see: rfkill list; to switch it on: sudo rfkill unblock wifi)"
    fi
}

install_missing() {
    local missing=()
    command -v iw >/dev/null || missing+=(iw)
    command -v dnsmasq >/dev/null || missing+=(dnsmasq-base)
    command -v rfkill >/dev/null || missing+=(rfkill)
    [[ -e /lib/firmware/regulatory.db ]] || missing+=(wireless-regdb)
    if ((${#missing[@]})); then
        say "Installing ${missing[*]}"
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${missing[@]}" >/dev/null
    fi
}

cmd_check() {
    need_network_manager
    command -v iw >/dev/null || die "'iw' is missing: sudo apt-get install iw"
    local interface phy found
    interface="${INTERFACE:-$(wifi_interface)}"
    [[ -n "$interface" ]] || die "no wifi interface found (see: nmcli device)"
    phy="$(cat "/sys/class/net/$interface/phy80211/name" 2>/dev/null || true)"
    echo "interface : $interface"
    echo "driver    : $(basename "$(readlink -f "/sys/class/net/$interface/device/driver" 2>/dev/null || echo unknown)")"
    echo "country   : $(iw reg get | awk '/^country/ { sub(":", "", $2); print $2; exit }') (00 = not set)"
    if [[ -n "$phy" ]]; then
        echo "5 GHz     : $(iw phy "$phy" info | grep -cE '\* 5[0-9]{3}(\.0)? MHz.*dBm' || true) channels allowed now"
    fi
    found="$(problems "$interface")"
    if [[ -n "$found" ]]; then
        while read -r line; do echo "problem   : $line"; done <<<"$found"
        exit 1
    fi
    echo "result    : access point mode is offered. Whether it works shows with 'on'."
}

# Asks for a setting's earlier value when no new one was given.
write_profile() {
    local interface="$1" ssid password uuid
    ssid="${SSID:-$(profile_value 802-11-wireless.ssid)}"
    ssid="${ssid:-Wildtrack}"
    password="${PASSWORD:-$(profile_value 802-11-wireless-security.psk)}"
    if [[ -z "$password" ]]; then
        password="$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'a-hjkmnp-z2-9' | cut -c1-12)"
    fi
    [[ "$ssid" =~ ^[A-Za-z0-9._-]([A-Za-z0-9\ ._-]{0,30}[A-Za-z0-9._-])?$ ]] ||
        die "the name may have up to 32 letters, digits, spaces and . _ -"
    # No spaces, quotes or backslashes: easy to type, and safe in the file below.
    [[ "$password" =~ ^[A-Za-z0-9.,:@%+=_!?-]{8,63}$ ]] ||
        die "the password needs 8 to 63 letters, digits or . , : @ % + = _ ! ? -"
    uuid="$(profile_value connection.uuid)"
    uuid="${uuid:-$(cat /proc/sys/kernel/random/uuid)}"

    # A file instead of `nmcli ... psk`, which would show the password in `ps`.
    # WPA2 with AES only, no WPA3 and no PMF: not every wifi driver on these
    # boards can do those as an access point, and every phone can do this.
    # autoconnect stays off until the network has really started once.
    install -m 600 /dev/null "$PROFILE_FILE"
    cat >"$PROFILE_FILE" <<EOF
[connection]
id=$PROFILE
uuid=$uuid
type=wifi
interface-name=$interface
autoconnect=false
autoconnect-priority=100

[wifi]
mode=ap
ssid=$ssid
powersave=2

[wifi-security]
key-mgmt=wpa-psk
proto=rsn;
pairwise=ccmp;
group=ccmp;
pmf=1
psk=$password

[ipv4]
method=shared
address1=$ADDRESS/24

[ipv6]
method=disabled
EOF
    nmcli connection load "$PROFILE_FILE" >/dev/null
    [[ -n "$(profile_value connection.uuid)" ]] || die "NetworkManager does not accept $PROFILE_FILE"

    # No router and no DNS server for the phones: this network leads nowhere,
    # so they should keep using their own internet connection next to it.
    mkdir -p "$(dirname "$DHCP_FILE")"
    cat >"$DHCP_FILE" <<'EOF'
# Written by Wildtrack's pi-wifi.sh
dhcp-option=3
dhcp-option=6
EOF
}

# The allowed channels depend on the country, and Linux forgets it at a reboot.
write_country() {
    cat >"$COUNTRY_UNIT" <<EOF
[Unit]
Description=Wifi country for the Wildtrack access point
Before=NetworkManager.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$(command -v iw) reg set $1

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable --quiet wildtrack-wifi-country.service
    # The kernel reads the list of countries once; it may only just be installed.
    iw reg reload 2>/dev/null || true
    systemctl restart wildtrack-wifi-country.service
    for _ in 1 2 3 4 5; do
        iw reg get | grep -q "^country $1:" && return
        sleep 0.4
    done
    echo "    the wifi driver does not take the country over; 5 GHz may not start" >&2
}

# NetworkManager reports success before the DHCP server has proven itself,
# and takes the network down again when that fails.
stays_up() {
    local pid_file="/run/nm-dnsmasq-$1.pid"
    sleep 3
    iw dev "$1" info | grep -q 'type AP' && [[ "$(active_on "$1")" == "$(profile_value connection.uuid)" ]] &&
        [[ -s "$pid_file" ]] && kill -0 "$(<"$pid_file")" 2>/dev/null
}

# Starts the network; on failure goes back to the wifi that was there before.
# Runs detached when the caller is logged in over that wifi.
cmd_switch() {
    local interface band previous channels candidate
    interface="$(profile_value connection.interface-name)"
    band="$1"
    previous="$(active_on "$interface")"
    case "$band" in
        5) channels="$CHANNELS_5" ;;
        2.4) channels="$CHANNELS_24" ;;
        *) channels="$CHANNELS_5 $CHANNELS_24" ;;
    esac
    for candidate in $channels; do
        nmcli connection modify "$PROFILE" wifi.band "${candidate%:*}" wifi.channel "${candidate#*:}"
        echo "    trying channel ${candidate#*:}"
        if nmcli --wait 30 connection up "$PROFILE" >/dev/null 2>&1 && stays_up "$interface"; then
            nmcli connection modify "$PROFILE" connection.autoconnect yes
            if [[ "$candidate" == bg:* && "$band" == auto ]]; then
                echo "    5 GHz did not start, so it is on 2.4 GHz: shared with the DJI microphones and Bluetooth"
            fi
            return 0
        fi
    done
    nmcli connection down "$PROFILE" >/dev/null 2>&1 || true
    if [[ -n "$previous" && "$previous" != "$(profile_value connection.uuid)" ]]; then
        nmcli --wait 30 connection up "$previous" >/dev/null 2>&1 || true
    fi
    echo "pi-wifi: the network did not start on any channel. Why: journalctl -u NetworkManager -u wpa_supplicant -n 60" >&2
    return 1
}

cmd_on() {
    need_network_manager
    local interface found country
    interface="${INTERFACE:-$(wifi_interface)}"
    [[ -n "$interface" ]] || die "no wifi interface found (see: nmcli device)"
    country="$COUNTRY"
    if [[ -z "$country" && -f "$COUNTRY_UNIT" ]]; then
        country="$(sed -n 's/^ExecStart=.* reg set //p' "$COUNTRY_UNIT")"
    fi
    [[ "$country" =~ ^[A-Z]{2}$ ]] || die "tell where you are, for example: --country NL"
    [[ "$BAND" =~ ^(auto|5|2\.4)$ ]] || die "--band is auto, 5 or 2.4"
    if ip -o -4 addr show | awk -v d="$interface" '$2 != d { print $4 }' | grep -q '^192\.168\.4\.'; then
        die "another interface is already on 192.168.4.x, the addresses this network uses"
    fi
    if ssh_over "$interface" && ! $OVER_WIFI; then
        die "you are logged in over $interface, and this ends that connection.
Log in over the network cable instead, or add --over-wifi and then join the new network."
    fi
    install_missing
    found="$(problems "$interface")"
    [[ -z "$found" ]] || die "$found"

    say "Setting the wifi country to $country"
    write_country "$country"
    say "Writing the network settings"
    write_profile "$interface"

    if ssh_over "$interface"; then
        print_login
        echo
        echo "Your login ends in 3 seconds. Join that network, then: ssh <user>@$ADDRESS"
        echo "If it does not appear within 3 minutes, the Pi is back on the wifi it was on."
        systemd-run --quiet --collect --unit "$SWITCH_UNIT" --on-active=3 --timer-property=AccuracySec=100ms \
            "$(readlink -f "$0")" _switch "$BAND"
        return
    fi
    say "Starting the network"
    cmd_switch "$BAND"
    print_login
    echo
    echo "It also starts at every boot. Then on the recorder:  wildtrack ... --web $ADDRESS:8080"
}

print_login() {
    echo "network   : $(profile_value 802-11-wireless.ssid)"
    echo "password  : $(profile_value 802-11-wireless-security.psk)"
    echo "web GUI   : http://$ADDRESS:8080"
}

cmd_status() {
    need_network_manager
    [[ -n "$(profile_value connection.uuid)" ]] || { echo "not set up"; return; }
    local interface
    interface="$(profile_value connection.interface-name)"
    print_login
    if [[ "$(active_on "$interface")" != "$(profile_value connection.uuid)" ]]; then
        echo "state     : off"
        return
    fi
    echo "state     : on, $(iw dev "$interface" info | sed -n 's/^\s*channel /channel /p')"
    echo "clients   : $(iw dev "$interface" station dump | grep -c '^Station' || true)"
    echo "at boot   : $(profile_value connection.autoconnect)"
}

cmd_off() {
    need_network_manager
    [[ -n "$(profile_value connection.uuid)" ]] || { echo "not set up"; return; }
    nmcli connection modify "$PROFILE" connection.autoconnect no
    echo "Off, also at the next boot. The Pi goes back to a wifi network it knows, if one is near."
    nmcli connection down "$PROFILE" >/dev/null 2>&1 || true
}

ACTION="${1:-}"
[[ $# -eq 0 ]] || shift
if [[ "$ACTION" == _switch ]]; then
    cmd_switch "${1:-auto}"
    exit
fi
COUNTRY="" SSID="" PASSWORD="" BAND=auto INTERFACE="" OVER_WIFI=false
while (($#)); do
    case "$1" in
        --over-wifi) OVER_WIFI=true; shift; continue ;;
        --country | --ssid | --password | --band | --interface) [[ $# -ge 2 ]] || die "$1 needs a value" ;;
        *) die "unknown option $1" ;;
    esac
    case "$1" in
        --country) COUNTRY="$(tr '[:lower:]' '[:upper:]' <<<"$2")" ;;
        --ssid) SSID="$2" ;;
        --password) PASSWORD="$2" ;;
        --band) BAND="$2" ;;
        --interface) INTERFACE="$2" ;;
    esac
    shift 2
done
case "$ACTION" in
    check | on | off | status) ;;
    *) sed -n '2,/^set -/{/^set -/d;s/^# \{0,1\}//;p;}' "$0"; exit 2 ;;
esac
[[ $EUID -eq 0 ]] || die "run this with sudo"
"cmd_$ACTION"
