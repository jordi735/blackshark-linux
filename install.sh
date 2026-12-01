#!/usr/bin/env bash
set -euo pipefail

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

die() { printf 'Install failed: %s\n' "$*" >&2; exit 1; }
require() { command -v "$1" >/dev/null 2>&1 || die "$1 is required"; }

ask() {
    local question="$1" default="$2" answer choices='y/N'
    if [[ "$default" == yes ]]; then
        choices='Y/n'
    fi
    while true; do
        printf '%s [%s] ' "$question" "$choices" >&2
        read -r answer || die "setup ended before confirmation"
        case "${answer,,}" in
            yes|y) return 0 ;;
            no|n) return 1 ;;
            '') [[ "$default" == yes ]]; return ;;
            *) printf 'Enter yes or no.\n' >&2 ;;
        esac
    done
}

install_xbox_usb_quirk() {
    local grub_defaults=/etc/default/grub
    local grub_dropins=/etc/default/grub.d
    local grub_config=/boot/grub/grub.cfg
    local kernel_cmdline=/proc/cmdline
    local dropin="$grub_dropins/60-blackshark-xbox.cfg"
    local option=usbcore.quirks=1532:0a55:r
    local assignment='GRUB_CMDLINE_LINUX_DEFAULT="${GRUB_CMDLINE_LINUX_DEFAULT:+$GRUB_CMDLINE_LINUX_DEFAULT }usbcore.quirks=1532:0a55:r"'
    local entry_pattern='^[[:space:]]*linux(efi)?[[:space:]].*[[:space:]]usbcore[.]quirks=1532:0a55:r([[:space:]]|$)'
    local file arg existing=false
    local -a boot_args

    [[ -f "$grub_defaults" && -d "$grub_dropins" ]] ||
        die "this option requires GRUB with /etc/default/grub.d support. See the README for kernel command-line setup."
    require sudo
    require update-grub
    require grub-script-check

    if [[ -e "$dropin" || -L "$dropin" ]]; then
        [[ -f "$dropin" && ! -L "$dropin" && "$(cat -- "$dropin")" == "$assignment" ]] ||
            die "custom GRUB settings exist at $dropin"
        existing=true
    fi

    for file in "$grub_defaults" "$grub_dropins"/*.cfg; do
        [[ "$file" != "$dropin" && -f "$file" ]] || continue
        [[ -r "$file" ]] || die "cannot check existing boot options in $file"
        if awk '/^[[:space:]]*#/ { next }; /usbcore[.]quirks=/ { found=1 } END { exit !found }' "$file"; then
            die "usbcore.quirks already appears in $file. Merge 1532:0a55:r into that argument as described in the README."
        fi
    done
    read -r -a boot_args < "$kernel_cmdline" || die "cannot read the current kernel command line"
    for arg in "${boot_args[@]}"; do
        if [[ "$arg" == usbcore.quirks=* ]] && { ! $existing || [[ "$arg" != "$option" ]]; }; then
            die "usbcore.quirks is already active. Merge 1532:0a55:r into the existing boot option as described in the README."
        fi
    done

    if ! $existing; then
        printf '%s\n' "$assignment" | sudo tee "$dropin" >/dev/null || die "could not write $dropin"
    fi
    if sudo update-grub && sudo grub-script-check "$grub_config" &&
        sudo grep -Eq "$entry_pattern" "$grub_config"; then
        printf 'Xbox quirk verified in GRUB. It will apply on the next normal Linux boot.\n'
        return
    fi

    if ! $existing; then
        if sudo rm -- "$dropin" && sudo update-grub; then
            die "could not verify the Xbox quirk in GRUB. Removed the new drop-in."
        fi
        die "could not verify the Xbox quirk or roll it back. Check $dropin and rerun sudo update-grub."
    fi
    die "could not verify the existing Xbox quirk in GRUB. Check the update-grub output."
}

case "$#:${1:-}" in
    1:--help) printf 'Usage: %s\nRun the interactive BlackShark setup.\n' "$0"; exit ;;
    0:) ;;
    *) die "usage: $0" ;;
esac

printf 'BlackShark setup\n\n'
install_programs=no
configure_xbox=no
enable_autostart=no
start_daemon=no
if ask 'Install or update the programs and user service?' yes; then install_programs=yes; fi
if ask 'Apply the Xbox USB workaround for future Linux boots (Mint or Ubuntu GRUB)?' no; then
    configure_xbox=yes
fi
if [[ "$install_programs" == yes ]]; then
    if ask 'Enable daemon autostart at login?' no; then enable_autostart=yes; fi
    if ask 'Start or restart the daemon now?' yes; then start_daemon=yes; fi
elif [[ "$configure_xbox" == no ]]; then
    printf 'No changes selected.\n'
    exit 0
fi

printf '\nPrograms and user service  %s\nXbox USB workaround       %s\n' "$install_programs" "$configure_xbox"
if [[ "$install_programs" == yes ]]; then
    printf 'Daemon autostart          %s\nStart or restart now      %s\n' "$enable_autostart" "$start_daemon"
fi
if ! ask 'Apply these changes?' no; then
    printf 'Setup canceled.\n'
    exit 0
fi
if [[ "$configure_xbox" == yes ]]; then
    install_xbox_usb_quirk
fi
if [[ "$install_programs" == no ]]; then
    exit 0
fi

# shellcheck source=pkg/layout.sh
source "$repo_dir/pkg/layout.sh"

require systemctl
require sudo
require udevadm

packaged_unit="$repo_dir/pkg/blacksharkd.service"
packaged_rule="$repo_dir/pkg/99-blackshark.rules"
rule_path="$udev_dir/99-blackshark.rules"
if [[ -e "$unit_path" || -L "$unit_path" ]]; then
    packaged_file "$unit_path" "$packaged_unit" || die "custom user unit exists at $unit_path"
fi
rule_owned=true
if [[ -e "$rule_path" || -L "$rule_path" ]]; then
    packaged_file "$rule_path" "$packaged_rule" || die "custom udev rule exists at $rule_path"
    rule_owned=false
    if matches_install_manifest "$rule_path" udev; then
        rule_owned=true
    fi
fi
[[ ! -L "$install_manifest" && ( ! -e "$install_manifest" || -f "$install_manifest" ) ]] ||
    die "unmanaged path exists at $install_manifest"

declare -A binary_sources=()
if [[ -f "$repo_dir/Cargo.toml" ]]; then
    require cargo
    require rustc
    require python3
    printf 'Building release binaries from source\n'
    cd -- "$repo_dir"
    host=$(rustc -vV | sed -n 's/^host: //p')
    [[ -n "$host" ]] || die "could not determine the Rust host target"
    artifacts=$(cargo build --locked --release --workspace --target "$host" --message-format=json-render-diagnostics |
        python3 "$repo_dir/pkg/cargo-executables.py")
    if [[ -n "$artifacts" ]]; then
        while IFS=$'\t' read -r bin executable; do
            [[ "$executable" = /* ]] || executable="$repo_dir/$executable"
            binary_sources["$bin"]="$executable"
        done <<< "$artifacts"
    fi
else
    printf 'Using release binaries\n'
    for bin in "${blackshark_bins[@]}"; do
        binary_sources["$bin"]="$repo_dir/$bin"
    done
fi

for bin in "${blackshark_bins[@]}"; do
    executable=${binary_sources[$bin]:-}
    [[ -f "$executable" && -x "$executable" ]] || die "missing executable for $bin"
    destination="$bin_dir/$bin"
    if [[ -e "$destination" || -L "$destination" ]]; then
        if ! matches_install_manifest "$destination" "$bin" && ! packaged_file "$destination" "$executable"; then
            die "unmanaged binary exists at $destination"
        fi
    fi
done

printf 'Applying headset device permissions\n'
if [[ ! -e "$rule_path" ]]; then
    sudo install -m644 -- "$packaged_rule" "$rule_path"
fi
sudo udevadm control --reload-rules
devices=$(blackshark_hidraw_nodes)
if [[ -n "$devices" ]]; then
    while IFS=$'\t' read -r _ _ _ syspath; do
        sudo udevadm trigger --action=add --settle "$syspath"
    done <<< "$devices"
fi

printf 'Installing binaries and the user service\n'
install -d -- "$bin_dir" "${unit_path%/*}" "${install_manifest%/*}"
install -m644 -- "$packaged_unit" "$unit_path"
manifest_temp=$(mktemp "${install_manifest%/*}/.installed.XXXXXX")
trap 'rm -- "$manifest_temp"' EXIT
for bin in "${blackshark_bins[@]}"; do
    install -m755 -- "${binary_sources[$bin]}" "$bin_dir/$bin"
    digest=$(file_hash "$bin_dir/$bin")
    printf '%s %s\n' "$bin" "$digest" >> "$manifest_temp"
done
if $rule_owned; then
    digest=$(file_hash "$rule_path")
    printf 'udev %s\n' "$digest" >> "$manifest_temp"
fi
mv -- "$manifest_temp" "$install_manifest"
trap - EXIT
systemctl --user daemon-reload
if [[ "$enable_autostart" == yes ]]; then
    systemctl --user enable blacksharkd.service
elif systemctl --user is-enabled --quiet blacksharkd.service; then
    systemctl --user disable blacksharkd.service
fi
if [[ "$start_daemon" == yes ]]; then
    systemctl --user restart blacksharkd.service
    printf 'Started the user service. Run %s/blackshark-ctl status to check the headset.\n' "$bin_dir"
else
    printf 'Run systemctl --user start blacksharkd.service when you want to start the daemon.\n'
fi

printf 'Installed BlackShark and its user service.\n'
if [[ ":$PATH:" != *":$bin_dir:"* ]]; then
    printf 'Add %s to PATH to use the BlackShark commands by name.\n' "$bin_dir"
fi
