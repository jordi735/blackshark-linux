# blackshark-ctl

Linux controls for the **Razer BlackShark V3 Pro** over its 2.4 GHz USB dongle. Check battery and
charging, adjust sidetone (how much of your microphone you hear), select an EQ preset, and set
active noise cancellation (ANC) and auto-shutoff. Use the GUI, system tray, or command line.

![Device tab showing connection, charging, ANC, and auto-shutoff](assets/Device_page.png)

## Supported hardware

| USB dongle | USB ID |
| --- | --- |
| BlackShark V3 Pro for PC | `1532:0577` |
| BlackShark V3 Pro for Xbox | `1532:0a55` |

Use the headset's 2.4 GHz wireless mode. Set the Xbox dongle's mode switch to **USB**. The project
recommends recent firmware for both the headset and dongle. The Xbox dongle has been tested on
Linux Mint with firmware `1.4.4`. [Firmware and pairing help](docs/troubleshooting.md#check-the-wireless-link)

## Get started

1. Follow [installation](docs/installation.md) to choose an archive or build from source. Source
   builds need Rust 1.95 or newer.
2. Run `./install.sh` in your Linux user session. Set up the programs and user service, then choose
   whether to start the daemon now and at login. Autostart defaults to off. Setup also offers the
   Xbox USB workaround on supported GRUB systems.
3. With the daemon running, use `blackshark-ctl status` to see whether it can talk to the headset.
   If `connected` is `true`, `blackshark-ctl battery` requests a fresh reading. Use
   `blackshark-gui` for settings or `blackshark-tray` for quick controls.

The daemon saves acknowledged settings in `$XDG_CONFIG_HOME/blackshark/config.toml` (default
`~/.config/blackshark/config.toml`) and restores them on reconnect. Both `status` and `status --json`
return the same JSON, including when a running daemon reports that the headset is disconnected.

If the Xbox dongle stops answering control commands after a USB replug, test the workaround for
the current boot before applying it through setup. [Xbox USB workaround](docs/troubleshooting.md#xbox-dongle-stops-replying-after-a-usb-replug)

## Documentation

| Guide | Covers |
| --- | --- |
| [Installation](docs/installation.md) | Source and release installs, setup choices, service control, and removal |
| [CLI reference](docs/cli.md) | Command examples, JSON fields, exit codes, and monitor output |
| [Desktop controls](docs/desktop.md) | GUI, tray, optional login startup, and PipeWire game/chat routing |
| [Troubleshooting](docs/troubleshooting.md) | Daemon, USB permissions, wireless pairing, Xbox replug workaround, and diagnostics |
| [Development and releases](docs/development.md) | Workspace checks, hardware smoke tests, and archive verification |
| [Optional kernel module](docs/kernel-module.md) | PC dongle battery reporting through Linux `power_supply` |

## How it works

`blacksharkd` opens the dongle's HID interface 5 and exposes the headset on the session D-Bus as
`net.blackshark1`. The CLI, GUI, and tray use that service. One daemon owns the name in each
session. Linux handles the dongle's USB audio independently.

## License

The Rust workspace is GPL-3.0-or-later. The optional kernel module declares GPL-2.0-or-later in
its source header. [LICENSE](LICENSE)
