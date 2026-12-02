# Install, update, and remove BlackShark

Run setup as your regular user with a systemd user manager and D-Bus session. Setup uses `sudo` for system changes such as installing the udev rule. Check [firmware and pairing](troubleshooting.md#check-the-wireless-link) if you have trouble connecting the headset.

## Install from a release

Archives produced by this checkout's release workflow target x86-64 GNU/Linux with glibc 2.39 or newer. The workflow builds and checks the archive on Ubuntu 24.04. On Ubuntu, the programs use the `libfontconfig1` and `libudev1` runtime packages.

The upstream `v0.1.7` archive predates the setup prompts and Xbox USB workaround described here. Build from the current source for those features, or follow the README bundled with an older release. [Upstream GitHub Releases](https://github.com/RiskRunner0/blackshark-linux/releases)

If you have an archive produced by this checkout's workflow, run these commands in the download directory and replace `vX.Y.Z` with the archive's tag.

```bash
archive=blackshark-ctl-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz
tar -xzf "$archive" && cd -- "${archive%.tar.gz}" && ./install.sh
```

## Build and install from source

Use stable [Rust](https://rustup.rs/) 1.95 or newer, a C compiler and linker, Python 3, `pkg-config`, and the development libraries. On Ubuntu 24.04, install the build dependencies and run setup from your checkout.

```bash
sudo apt install git build-essential python3 pkg-config libfontconfig-dev libxkbcommon-dev libdbus-1-dev libudev-dev
git clone https://github.com/jordi735/blackshark-linux.git
cd blackshark-linux
./install.sh
```

## Answer the setup prompts

Press Enter to accept the default shown at each prompt.

| Prompt | Default | Effect |
|---|---|---|
| Install or update the programs and user service? | Yes | Installs four programs in `~/.local/bin`, the systemd user unit and `/etc/udev/rules.d/99-blackshark.rules`. |
| Apply the Xbox USB workaround for future Linux boots? | No | Configures GRUB on Mint or Ubuntu for the Xbox dongle. See [troubleshooting](troubleshooting.md) for when to use it. |
| Enable daemon autostart at login? | No | Sets login autostart. Choosing No disables existing login autostart. |
| Start or restart the daemon now? | Yes | Starts the installed daemon immediately or restarts it to use the update. |
| Apply these changes? | No | Confirm with Yes to apply your selections. |

The daemon prompts appear only when you choose to install the programs. Answer No at both to use manual startup. The start prompt controls whether setup initiates a service restart. To stop an existing daemon, use its service or terminal. Choosing No at the first two prompts reports `No changes selected.` and exits successfully. A No or blank final answer cancels setup. Closing input before confirmation exits with an error.

Setup uses an absolute `XDG_CONFIG_HOME` for the user unit and an absolute `XDG_DATA_HOME` for its ownership manifest. The default paths are `~/.config/systemd/user/blacksharkd.service` and `~/.local/share/blackshark/installed.sha256`. Add `~/.local/bin` to your `PATH` to use the commands by name. Setup reports conflicts with custom units, udev rules, or existing binaries it cannot verify.

On Ubuntu, install `usbutils` for `lsusb` and `pulseaudio-utils` for `pactl` if you need the checks in the troubleshooting or desktop guides.

## Run the daemon on demand

With login autostart off, start the service when you need it and stop it when you are done.

```bash
systemctl --user start blacksharkd.service
~/.local/bin/blackshark-ctl status
systemctl --user stop blacksharkd.service
```

## Back up or edit your settings

The daemon reads `$XDG_CONFIG_HOME/blackshark/config.toml` at startup, with `~/.config/blackshark/config.toml` as the default. Back up this file to keep your preferences when moving to another user account. Use the CLI or desktop controls for routine changes.

Stop the daemon before directly editing or restoring your config. The daemon fills omitted fields with the defaults below. If parsing fails, check the daemon log for `could not load config, using defaults`. [Setting ranges and EQ startup behavior](cli.md#query-and-control-the-headset)

```toml
sidetone = 0
eq_preset = 0
anc_enabled = false
anc_level = 1
power_savings_minutes = 0
```

## Remove the managed installation

Run `./uninstall.sh` as your regular user from the checkout or unpacked bundle. It stops and disables the packaged service and removes the programs and udev rule it can verify as managed. The default keeps your saved headset settings.

Use `./uninstall.sh --purge` to also remove `$XDG_CONFIG_HOME/blackshark/config.toml`, which defaults to `~/.config/blackshark/config.toml`. When the config is a symlink, purge removes the link itself. Manage manually installed desktop files, external udev rules, and the [Xbox boot workaround](troubleshooting.md) separately.

## Identify the installed build

Setup prints `Building release binaries from source` when `Cargo.toml` is next to `install.sh` and `Using release binaries` when it copies the archive's executables.

Check which commands your shell finds and compare the user service PID with the session-bus owner.

```bash
type -a blackshark-ctl blacksharkd blackshark-gui blackshark-tray
blackshark-ctl --version
systemctl --user show -p FragmentPath -p ExecStart -p MainPID blacksharkd.service
busctl --user status net.blackshark1
```

Source and release builds can report the same version. Run `sha256sum "$HOME/.local/bin/blacksharkd" ./blacksharkd` from the unpacked release directory to compare the installed file with the archive. To compare the running daemon, use `/proc/<PID>/exe` for the session-bus owner's PID.

## Collect setup diagnostics

Run `pkg/diagnose.sh > blackshark-diagnostics.txt` as the user running the daemon. The default run is read-only. Add `--debug-restart` only when the packaged service owns the session-bus name. It stops the service for a 15-second debug run and tries to restart it when finished. Review the report before sharing. See [troubleshooting](troubleshooting.md) for further checks.
