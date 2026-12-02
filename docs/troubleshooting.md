# Troubleshooting

## Identify the failing connection

Run these commands as the desktop user who runs BlackShark.

```bash
blackshark-ctl status
busctl --user status net.blackshark1
```

If the CLI reports that it cannot reach `blacksharkd`, check the D-Bus owner and start the daemon
from that desktop session. If the CLI shows `"connected": false`, the daemon is reachable and is
still waiting for the USB or wireless link. Check its log to tell those cases apart.

```bash
systemctl --user status blacksharkd.service
journalctl --user -u blacksharkd.service -n 80 --no-pager
```

Those commands refer to the installed service. For a foreground daemon, check its terminal. For a
daemon started under a different user unit, use the unit name reported by `busctl --user status`.
If a new daemon reports `blacksharkd is already running on the session bus`, use the existing owner
or stop it through the terminal or service that started it. [Service startup](installation.md)

| Daemon log | What to check |
| --- | --- |
| `no HID interface 5` | The daemon saw the dongle but could not find the expected control interface. Include USB and kernel details in a report. |
| `cannot open dongle` | Confirm the USB ID and hidraw permissions below. |
| `dongle responds, headset does not` | Check headset power, wireless mode, firmware, and pairing. |
| `dongle itself is not responding` | USB audio can still be active while the HID control interface is silent. Check the Xbox workaround for `1532:0a55`. |
| `headset connected` | Control is ready. `blackshark-ctl battery` requests a fresh reading. |

The running daemon retries roughly every five seconds after it detects a lost link. A dongle
without link notices may only show idle sleep after a battery poll. Normal idle polling while
connected runs every five minutes.

## Check USB detection and permissions

```bash
lsusb -d 1532:0577
lsusb -d 1532:0a55
pkg/diagnose.sh
```

Match the result to your edition. The diagnostics label each matching hidraw node with its USB
interface number. The daemon needs read and write access to interface `05`. If the dongle appears
in `lsusb` and access is missing, verify that setup installed the packaged udev rule and that the
rule was applied to the device. Setup reloads the rules and triggers matching devices already
present. Reconnecting the dongle reapplies the rules. [Installation](installation.md)

## Check the wireless link

Power on the headset and select its 2.4 GHz wireless mode. Set the Xbox dongle's mode switch to
**USB** for Linux. If the dongle answers but the headset stays disconnected, check firmware and
pairing for your edition. The project's 1.3.x firmware recommendation comes from a report where
upgrading from 1.2.x to 1.3.2 restored the link. The Xbox setup in this repository was verified
with firmware 1.4.4. [Firmware compatibility report](https://github.com/RiskRunner0/blackshark-linux/issues/1)

Use the edition-specific firmware updater for both the dongle and headset. If the pairing was
lost, use Razer's Windows pairing utility. [Razer Xbox support](https://mysupport.razer.com/app/answers/detail/a_id/15476) · [Razer pairing guide](https://mysupport.razer.com/app/answers/detail/a_id/6188) · [Project pairing report](https://github.com/RiskRunner0/blackshark-linux/issues/7)

The `bcdDevice` field from `lsusb` is a USB device revision. Check the headset firmware through
`firmware_version` in `blackshark-ctl status`. This field can be empty until a firmware read succeeds.

## Xbox dongle stops replying after a USB replug

Use this workaround when Linux sees `1532:0a55` and the dongle-local probe times out after a replug.
The kernel's `r` quirk changes the initial USB configuration request to 255 bytes. It restored
control on Linux Mint with kernel `7.0.0-44-generic` and firmware `1.4.4`.
[Linux kernel parameter reference (`usbcore.quirks`)](https://docs.kernel.org/admin-guide/kernel-parameters.html#kernelparameters)

### Test it for this boot

On a kernel that supports `r`, inspect the runtime setting first.

```bash
cat /sys/module/usbcore/parameters/quirks
```

If the setting is empty and the kernel does not already apply this quirk to the dongle, set it for
the current boot. With existing entries, preserve them by merging the Xbox entry into the
comma-separated list. Keep a single entry per USB device ID.

```bash
printf '%s' '1532:0a55:r' | sudo tee /sys/module/usbcore/parameters/quirks >/dev/null
```

Replug the dongle when you can interrupt audio. The option takes effect during the new USB
enumeration. With the headset on and daemon running, verify control with `blackshark-ctl battery`.

### Keep it across boots

On Linux Mint or Ubuntu with GRUB and no existing `usbcore.quirks=` argument, run `./install.sh`
and answer **yes** to the Xbox USB workaround. For a boot-only setup, answer **no** to installing
or updating the programs and user service, then confirm. Setup adds
`/etc/default/grub.d/60-blackshark-xbox.cfg`, regenerates GRUB, and verifies the result. The
boot-only setup leaves daemon autostart as it was.

On other bootloaders, add `usbcore.quirks=1532:0a55:r` to the normal Linux kernel command line.
If `usbcore.quirks=` is already present, merge the flag into that option. After a normal Linux
boot, check the argument and test with the daemon running.

```bash
tr ' ' '\n' </proc/cmdline | grep '^usbcore\.quirks='
blackshark-ctl battery
```

To undo the setup wizard's change, remove the GRUB drop-in and run `sudo update-grub`. Remove the
override if the kernel later enables the quirk for `1532:0a55` by default, because `r` toggles the
kernel's built-in bit.

## Collect diagnostics

From the source checkout or unpacked release, run the diagnostics while the problem is present.

```bash
pkg/diagnose.sh > blackshark-diagnostics.txt 2>&1
```

The default run reads USB, permissions, audio, daemon status, and the installed unit's journal.
It also identifies which BlackShark commands are on `PATH`. If you're running a source build, put
its binaries on `PATH` when collecting diagnostics and include its startup log separately.

Use `--debug-restart` for a short debug capture when the packaged `blacksharkd.service` is running
and owns the D-Bus name. The script briefly stops that service, runs a foreground daemon for up to
15 seconds, and attempts to restore the previous service. For a foreground source daemon, set
`RUST_LOG=blacksharkd=debug,blackshark_device=debug` when launching it.

```bash
pkg/diagnose.sh --debug-restart > blackshark-debug.txt 2>&1
```

Include the headset edition, USB ID, kernel version, observable symptom, and whether it followed
sleep or a USB replug. Review the report for local paths and account details before attaching it
to an issue.
