#!/usr/bin/env bash
set -uo pipefail

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd) || exit 1
# shellcheck source=pkg/layout.sh
source "$repo_dir/pkg/layout.sh"

purge=false
if (( $# == 1 )) && [[ "$1" == --purge ]]; then
    purge=true
elif (( $# != 0 )); then
    printf 'Usage: %s [--purge]\n' "$0" >&2
    exit 2
fi

failed=false
incomplete() {
    printf 'Uninstall incomplete: %s\n' "$*" >&2
    failed=true
}

if packaged_file "$unit_path" "$repo_dir/pkg/blacksharkd.service"; then
    if ! fragment=$(systemctl --user show --property=FragmentPath --value blacksharkd.service); then
        incomplete "could not verify the installed user service"
    elif [[ -n "$fragment" && "$fragment" != "$unit_path" ]]; then
        incomplete "another BlackShark user service is loaded from $fragment"
    elif ! systemctl --user disable --now blacksharkd.service; then
        incomplete "could not disable and stop the installed BlackShark service"
    else
        for bin in "${blackshark_bins[@]}"; do
            path="$bin_dir/$bin"
            [[ -e "$path" || -L "$path" ]] || continue
            if matches_install_manifest "$path" "$bin" || {
                [[ ! -e "$install_manifest" && ! -L "$install_manifest" && ! -f "$repo_dir/Cargo.toml" ]] &&
                    packaged_file "$path" "$repo_dir/$bin"
            }; then
                rm -- "$path" || incomplete "could not remove $path"
            else
                printf 'Preserved unmanaged or unverifiable binary %s\n' "$path"
            fi
        done

        rule_path="$udev_dir/99-blackshark.rules"
        if matches_install_manifest "$rule_path" udev; then
            if sudo rm -- "$rule_path"; then
                sudo udevadm control --reload-rules || incomplete "could not reload udev rules"
            else
                incomplete "could not remove $rule_path"
            fi
        elif [[ -e "$rule_path" || -L "$rule_path" ]]; then
            printf 'Preserved unmanaged or modified udev rule %s\n' "$rule_path"
        fi

        # Keep the disabled unit as the ownership marker if cleanup needs to be retried.
        if ! $failed; then
            rm -- "$unit_path" || incomplete "could not remove $unit_path"
            if [[ -f "$install_manifest" && ! -L "$install_manifest" ]]; then
                rm -- "$install_manifest" || incomplete "could not remove $install_manifest"
            fi
            systemctl --user daemon-reload || incomplete "could not reload the user service manager"
        fi
    fi
elif [[ -e "$unit_path" || -L "$unit_path" ]]; then
    printf 'Preserved customized user service and binaries at %s and %s\n' "$unit_path" "$bin_dir"
else
    printf 'No packaged user service found at %s\n' "$unit_path"
fi

settings="$config_dir/blackshark/config.toml"
if [[ -e "$settings" || -L "$settings" ]]; then
    if $purge && ! $failed; then
        rm -- "$settings" || incomplete "could not remove $settings"
    else
        printf 'Kept %s. Use --purge to remove it.\n' "$settings"
    fi
fi

if $failed; then
    exit 1
fi
printf 'Uninstall finished.\n'
