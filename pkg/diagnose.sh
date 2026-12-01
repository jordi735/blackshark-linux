#!/usr/bin/env bash
# Collect device and daemon diagnostics. --debug-restart briefly stops a managed daemon.
set -uo pipefail

pkg_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd) || exit 1
# shellcheck source=pkg/layout.sh
source "$pkg_dir/layout.sh"

case "${1:-}" in
    ""|--debug-restart) ;;
    *) printf 'Usage: %s [--debug-restart]\n' "$0" >&2; exit 2 ;;
esac
if (( $# > 1 )); then
    printf 'Usage: %s [--debug-restart]\n' "$0" >&2
    exit 2
fi

section() { printf '\n===== %s =====\n' "$*"; }
run() { printf '$ %s\n' "$*"; "$@" 2>&1 || true; }
fail() { printf '%s\n' "$*" >&2; exit 1; }

section 'system'
run uname -srm
grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release
printf 'session: %s / %s\n' "${XDG_SESSION_TYPE:-?}" "${XDG_CURRENT_DESKTOP:-?}"
run id

section 'installed binaries'
for bin in "${blackshark_bins[@]}"; do
    type -a -p "$bin" || printf '%s: NOT FOUND\n' "$bin"
done
command -v blackshark-ctl >/dev/null && run blackshark-ctl --version

section 'USB headset dongles'
for pid in 0577 0a55; do
    lsusb -d "1532:$pid" || printf '%s\n' "No listed USB device for 1532:$pid"
done

section 'BlackShark hidraw nodes'
devices=$(blackshark_hidraw_nodes)
if [[ -n "$devices" ]]; then
    while IFS=$'\t' read -r node interface product _; do
        device="$device_dir/$node"
        printf '%s (1532:%s, USB interface %s)\n' "$device" "$product" "$interface"
        if [[ -e "$device" ]]; then
            run ls -l -- "$device"
            if [[ -r "$device" && -w "$device" ]]; then
                printf '  access: readable and writable\n'
            else
                printf '  access: missing read or write permission\n'
            fi
        else
            printf '  access: device node is missing\n'
        fi
    done <<< "$devices"
else
    printf 'No BlackShark hidraw interfaces found in sysfs.\n'
fi

section 'udev rule'
run cat "$udev_dir/99-blackshark.rules"

section 'audio devices'
(pactl list short sinks 2>/dev/null | grep -i razer) || printf 'No Razer audio sink listed.\n'

section 'daemon'
run systemctl --user status blacksharkd.service --no-pager -l
run busctl --user introspect net.blackshark1 /net/blackshark1/Headset net.blackshark1.Headset
run blackshark-ctl status

section 'daemon log (last 80 lines)'
run journalctl --user -u blacksharkd.service -n 80 --no-pager

if [[ "${1:-}" != --debug-restart ]]; then
    exit 0
fi

section 'daemon debug run (15 seconds)'
packaged_file "$unit_path" "$pkg_dir/blacksharkd.service" || fail 'Debug restart requires the packaged BlackShark user service.'
fragment=$(systemctl --user show --property=FragmentPath --value blacksharkd.service) || fail 'Could not identify the loaded user unit.'
[[ "$fragment" == "$unit_path" ]] || fail 'The loaded BlackShark service is not the packaged user unit.'
daemon_pid=$(systemctl --user show --property=MainPID --value blacksharkd.service) || fail 'Could not identify the daemon process.'
[[ "$daemon_pid" =~ ^[1-9][0-9]*$ ]] || fail 'The packaged BlackShark service is not running.'

bus_daemon_call() {
    busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus "$1" s net.blackshark1
}
owner_pid=$(bus_daemon_call GetConnectionUnixProcessID) || fail 'Could not identify the BlackShark session-bus owner.'
[[ "$owner_pid" == "u $daemon_pid" ]] || fail 'A different daemon owns the BlackShark bus name.'
[[ -x "$bin_dir/blacksharkd" ]] || fail "Missing packaged executable $bin_dir/blacksharkd."
command -v timeout >/dev/null || fail 'timeout is required for a debug restart.'

restore_service() {
    local status=$? owned current_pid current_owner
    trap - EXIT INT TERM
    owned=$(bus_daemon_call NameHasOwner) || fail 'Could not verify that it is safe to restore the packaged service.'
    if [[ "$owned" != 'b false' ]]; then
        current_pid=$(systemctl --user show --property=MainPID --value blacksharkd.service)
        current_owner=$(bus_daemon_call GetConnectionUnixProcessID)
        if [[ "$current_pid" =~ ^[1-9][0-9]*$ && "$current_owner" == "u $current_pid" ]]; then
            exit "$status"
        fi
        fail 'Could not restore the packaged service because a different daemon owns the BlackShark bus name.'
    fi
    if ! systemctl --user start blacksharkd.service; then
        printf 'Could not restore the packaged BlackShark service.\n' >&2
        exit 1
    fi
    exit "$status"
}
trap restore_service EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
systemctl --user stop blacksharkd.service || fail 'Could not stop the packaged BlackShark service.'
owned=$(bus_daemon_call NameHasOwner) || fail 'Could not check the BlackShark session-bus owner after stopping the service.'
[[ "$owned" == 'b false' ]] || fail 'Another daemon acquired the BlackShark bus name before the debug run.'

RUST_LOG=blacksharkd=debug,blackshark_device=debug NO_COLOR=1 \
    timeout --kill-after=3s 15s "$bin_dir/blacksharkd"
debug_status=$?
if (( debug_status == 124 )); then
    exit 0
fi
exit "$debug_status"
