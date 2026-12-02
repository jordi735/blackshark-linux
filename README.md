# blackshark-ctl

Linux userspace driver for the **Razer BlackShark V3 Pro** wireless headset (PC and Xbox editions).
Controls sidetone, EQ presets, ANC and power savings without Razer Synapse or Windows.

![Device tab showing battery, connection status and audio controls](assets/Device_page.png)

## Features

- Sidetone (0–15), five confirmed EQ presets (slots 0–4), ANC (on/off, level 1–4), and power-savings timeout
- Battery percentage and charging state
- Settings persist in `$XDG_CONFIG_HOME/blackshark/config.toml` (default `~/.config/blackshark/config.toml`) and are restored on reconnect
- System tray, settings GUI and a scriptable CLI (`status --json` for waybar)

![System tray menu with headset controls and daemon status](assets/tray_icon.png)

## Install

Requires Linux with a systemd user session. The release workflow targets x86-64 GNU/Linux
with glibc 2.39 or newer and checks new archives on Ubuntu 24.04. Desktop use has been
tested on Arch/CachyOS (KDE, Wayland).

1. Download the latest tarball from [Releases](https://github.com/RiskRunner0/blackshark-linux/releases).
2. Set `archive` to the downloaded filename and run these commands.
   ```bash
   archive=blackshark-ctl-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz
   tar -xzf "$archive" && cd -- "${archive%.tar.gz}" && ./install.sh
   ```
3. Review the setup choices and confirm. Replug the dongle after installing the udev rule.

To build from source, clone the repo and install stable [Rust](https://rustup.rs) 1.95 or newer,
Python 3, `pkg-config`, and development packages for fontconfig, xkbcommon, D-Bus, and udev. On
Ubuntu 24.04 the build packages are `libfontconfig-dev`, `libxkbcommon-dev`,
`libdbus-1-dev`, and `libudev-dev`. Run `./install.sh` as your regular user.

Setup asks whether to install the programs and user service, apply the Xbox USB workaround,
enable daemon autostart, and start the daemon now. A regular install uses `sudo` to configure
udev and places the programs in `~/.local/bin`. Autostart defaults to off. To start or stop
an installed daemon manually, use `systemctl --user start blacksharkd.service` or
`systemctl --user stop blacksharkd.service`.

**Firmware 1.3.x or later is required** on both the headset and the dongle (update via Synapse on Windows).

Run `./uninstall.sh` to remove the managed install. Add `--purge` to delete your saved settings.

## Usage

```bash
blackshark-ctl status [--json]
blackshark-ctl battery
blackshark-ctl sidetone <0-15>
blackshark-ctl eq <0-8>                       # 0 = Flat, 1–4 = confirmed presets
blackshark-ctl anc <on|off> [level 1-4]
blackshark-ctl power-savings <0|15|30|45|60>  # minutes
blackshark-ctl monitor                        # stream live changes
```

`status` and `status --json` print the same JSON. If the daemon is running and the headset is
disconnected, the command exits successfully with `"connected": false` and cached or default values.
If the daemon is unreachable, the command prints an error and exits nonzero.
`monitor` follows daemon restarts and prints the current state when the daemon returns.
EQ slots 5–8 are accepted as placeholders and send the same Flat curve as slot 0.

`blackshark-gui` opens the settings panel (its Advanced tab has daemon controls, a log viewer and the
experimental PipeWire game/chat mix). `blackshark-tray` shows battery and quick toggles. To start the
tray on login, install its desktop file in your autostart directory.

```bash
install -D -m644 pkg/blackshark-tray.desktop "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/blackshark-tray.desktop"
```

## Troubleshooting

If `blackshark-ctl status` reports `"connected": false`, check the daemon log:

```bash
journalctl --user -u blacksharkd -f
```

| Log line | Meaning |
|---|---|
| `cannot open dongle: ... not visible` | Dongle unplugged, or no permission on `/dev/hidraw*`. Replug it after installing. |
| `cannot open dongle: ... no HID interface 5` | Different interface layout on your firmware. Please open an issue. |
| `dongle responds, headset does not` | The USB control link works. Check headset power, wireless mode, and pairing. |
| `dongle itself is not responding` | The USB device may be visible and still play audio while its control interface is silent. |
| `headset connected` | Working. |

If the dongle answers and the headset stays disconnected, check that the headset is on, in 2.4 GHz
mode (green LED), and on firmware 1.3.x+. To recover a lost pairing, use Razer's pairing tool on
Windows ([#7](https://github.com/RiskRunner0/blackshark-linux/issues/7)). If the dongle itself stays
silent after a replug, check the Xbox workaround below or collect diagnostics while it is in that state.

### Xbox dongle stops replying after a USB replug

If `lsusb -d 1532:0a55` finds the Xbox dongle and audio works but the daemon reports
`dongle itself is not responding`, the dongle may need a 255-byte USB configuration request
during enumeration. The `r` quirk restored control after a replug on Linux Mint with kernel
`7.0.0-44-generic` and firmware `1.4.4`. [Linux kernel quirk reference](https://docs.kernel.org/admin-guide/kernel-parameters.html#usbcore-quirks)

On a kernel that supports `r`, add `usbcore.quirks=1532:0a55:r` to the Linux kernel command line.
If `usbcore.quirks=` is already present, merge the Xbox quirk into that option's comma-separated
list. Keep a single entry per USB device ID.

On Linux Mint or Ubuntu with GRUB and no existing `usbcore.quirks=` argument, run `./install.sh`
and answer **yes** to the Xbox USB workaround. To apply only the workaround, answer **no** to
installing or updating the programs and user service, then confirm. Setup adds
`/etc/default/grub.d/60-blackshark-xbox.cfg` and regenerates GRUB. The boot-only setup leaves
the daemon's autostart setting alone.

After the next normal Linux boot, check `/proc/cmdline` and test `blackshark-ctl battery` with the
daemon running. To undo the change, remove the drop-in and run `sudo update-grub`. Remove the
override if the kernel later enables the quirk for `1532:0a55` by default, because `r` toggles the
kernel's built-in bit.

### Collect diagnostics

When opening an issue, collect diagnostics and review the file before sharing it.

```bash
pkg/diagnose.sh > blackshark-diagnostics.txt
```

The default diagnostics run collects state without stopping or starting the daemon. To
include a 15-second debug run, add `--debug-restart` while the packaged service owns the
session-bus name. It briefly stops the service and restores it afterward.

```bash
pkg/diagnose.sh --debug-restart > blackshark-debug.txt 2>&1
```

## How it works

```
blackshark-ctl / -tray / -gui ──D-Bus (net.blackshark1, session bus)──> blacksharkd ──hidapi──> dongle (USB)
```

`blacksharkd` is the only process that touches `/dev/hidraw*`; everything else talks to it over D-Bus.
Crates live in `crates/` (`protocol`, `device`, `blackshark-client`, `blacksharkd`, and the three front ends).

The udev rule (`pkg/99-blackshark.rules`) matches USB `1532:0577` (PC) and `1532:0a55` (Xbox), tags the
device `uaccess` and grants the `users` group access. The control interface is HID interface 5
(64-byte reports, report ID `0x02`) using Razer's custom protocol.

The optional C module in `kernel/` exposes battery and charging through Linux `power_supply`
for the PC dongle (`1532:0577`). Build it separately with LLVM and matching kernel headers.

## License

The Rust workspace is GPL-3.0-or-later. The optional kernel module declares GPL-2.0-or-later
in its source header. [LICENSE](LICENSE) · [Kernel module](kernel/hid-blackshark.c)
