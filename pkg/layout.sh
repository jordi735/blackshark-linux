# Paths shared by the installer, uninstaller, and diagnostics.
config_dir="${XDG_CONFIG_HOME:-$HOME/.config}"
data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
[[ "$config_dir" = /* ]] || config_dir="$HOME/.config"
[[ "$data_dir" = /* ]] || data_dir="$HOME/.local/share"
bin_dir="$HOME/.local/bin"
unit_path="$config_dir/systemd/user/blacksharkd.service"
install_manifest="$data_dir/blackshark/installed.sha256"
udev_dir=/etc/udev/rules.d
hidraw_dir=/sys/class/hidraw
device_dir=/dev
blackshark_bins=(blacksharkd blackshark-ctl blackshark-tray blackshark-gui)

packaged_file() {
    [[ -f "$1" && ! -L "$1" ]] && cmp -s -- "$1" "$2"
}

file_hash() {
    local digest
    digest=$(sha256sum < "$1") || return
    printf '%s\n' "${digest%% *}"
}

matches_install_manifest() {
    local file="$1" name="$2" entry digest
    [[ -f "$file" && ! -L "$file" && -f "$install_manifest" && ! -L "$install_manifest" ]] || return 1
    while IFS=' ' read -r entry digest; do
        if [[ "$entry" == "$name" && "$digest" =~ ^[0-9a-f]{64}$ ]]; then
            [[ "$(file_hash "$file")" == "$digest" ]]
            return
        fi
    done < "$install_manifest"
    return 1
}

blackshark_hidraw_nodes() {
    local node syspath parent interface vendor product
    for node in "$hidraw_dir"/hidraw*; do
        [[ -e "$node" ]] || continue
        syspath=$(readlink -f -- "$node") || continue
        parent="$syspath"
        interface=""
        while [[ -n "$parent" && "$parent" != / ]]; do
            if [[ -z "$interface" && -r "$parent/bInterfaceNumber" ]]; then
                IFS= read -r interface 2>/dev/null < "$parent/bInterfaceNumber" || true
            fi
            if [[ -r "$parent/idVendor" && -r "$parent/idProduct" ]]; then
                IFS= read -r vendor 2>/dev/null < "$parent/idVendor" || break
                IFS= read -r product 2>/dev/null < "$parent/idProduct" || break
                if [[ "$vendor" == 1532 && ( "$product" == 0577 || "$product" == 0a55 ) ]]; then
                    printf '%s\t%s\t%s\t%s\n' "${node##*/}" "${interface:-unknown}" "$product" "$syspath"
                fi
                break
            fi
            parent="${parent%/*}"
        done
    done
}
