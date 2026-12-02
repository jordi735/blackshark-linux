# Optional PC dongle kernel module

The external module in `kernel/hid-blackshark.c` exposes headset presence, battery percentage, and charging through Linux `power_supply` for the BlackShark V3 Pro PC wireless dongle (`1532:0577`). Use `blacksharkd` with the CLI, GUI, or tray for headset settings and battery status on the PC or Xbox (`1532:0a55`) dongle. Build the module from a source checkout. The installer and release archive cover the userspace tools.

## Build and inspect

Use a prepared build tree or distribution headers for the target kernel, with loadable modules enabled. `kernel/Makefile` uses GNU Make, Clang, LLD, and the LLVM utilities on `PATH`. It defaults to `/lib/modules/$(uname -r)/build`. Set `KDIR` to select a different prepared build tree. [Linux external-module build guide](https://docs.kernel.org/kbuild/modules.html)

From the repository root:

```sh
(cd kernel && make)
```

For a GCC-built kernel, you can invoke kbuild directly with the matching compiler. This example uses the GCC 13 toolchain for Ubuntu's `7.0.0-44-generic` x86-64 kernel:

```sh
(cd kernel && make -C "/lib/modules/$(uname -r)/build" M="$PWD" CC=x86_64-linux-gnu-gcc-13 modules)
```

After a successful build, use `modinfo` from `kmod` to inspect the module without loading it:

```sh
modinfo -F alias ./kernel/hid-blackshark.ko
modinfo -F vermagic ./kernel/hid-blackshark.ko
```

The USB HID alias should contain `v00001532p00000577`. The first `vermagic` field should match the target kernel release. Rebuild when that release changes. Kernels that enforce module signing require a signature from a trusted key. [Linux module signing guide](https://docs.kernel.org/admin-guide/module-signing.html)

## Test battery reporting separately

The module leaves the hidraw interface available and sends its own battery queries. The module and daemon can see the same HID replies, and their requests run independently. Test battery reporting with the userspace daemon stopped. [Linux HID core report dispatch](https://github.com/torvalds/linux/blob/v7.0/drivers/hid/hid-core.c#L2139-L2145)

On a test system where the module is already installed and bound, inspect its cached readings:

```sh
cat /sys/class/power_supply/blackshark-headset/uevent
```

Check that `POWER_SUPPLY_PRESENT`, `POWER_SUPPLY_CAPACITY`, and `POWER_SUPPLY_STATUS` follow the headset. The module polls battery level every five minutes after its initial sample. Include the kernel release and the dongle firmware when reporting unexpected battery readings.
