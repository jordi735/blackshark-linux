# Development and verification

## Build and test the workspace

Use stable Rust 1.95 or newer with `rustfmt`, `clippy`, a C compiler and a linker. On Debian or Ubuntu, install `libfontconfig-dev`, `libxkbcommon-dev`, `libdbus-1-dev`, `libudev-dev` and `pkg-config`. Install `dbus-daemon` and Python 3 for the tests.

Run these commands from the checkout root.

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo build --locked --workspace
cargo test --locked --workspace
python3 tests/packaging.py
```

The `.github/workflows/ci.yml` workflow runs these checks on pushes and pull requests targeting `master`. It also runs `cargo check --locked -p <crate>` for each executable crate to catch missing features that a workspace build can mask. The `.github/workflows/audit.yml` workflow runs the dependency audit weekly and on pushes that change `Cargo.lock`.

The Rust tests simulate HID traffic, exercise reconnect and settings persistence, and start private D-Bus instances for client, CLI, and daemon ownership checks. For a focused pass, run `cargo test --locked -p blackshark-client --test observer` or `cargo test --locked -p blackshark-ctl --test session_bus`. The packaging tests run the setup, uninstall, and diagnostics scripts with temporary paths and stubbed Cargo, systemd, udev, and GRUB commands. These tests run without a headset or an installed service.

## Inspect the D-Bus interface

When changing the daemon API, keep `crates/blacksharkd/src/dbus.rs` and the typed proxy in `crates/blackshark-client/src/lib.rs` in sync. The GUI, tray, and CLI monitor use the shared client observer to follow daemon restarts. `BatteryChanged` carries a byte percentage and a boolean charging flag. Older daemons can provide charging through this signal even if they lack the `Charging` property.

To inspect the running daemon's methods, properties, and signals from its desktop session, run the following command.

```bash
busctl --user introspect net.blackshark1 /net/blackshark1/Headset net.blackshark1.Headset
```

## Smoke-test in a Linux desktop session

With an existing daemon and a paired headset, the source-built CLI can read status and observe changes on your normal session bus. Run these commands one at a time.

```bash
cargo run --locked -p blackshark-ctl -- status
cargo run --locked -p blackshark-ctl -- status --json
cargo run --locked -p blackshark-ctl -- battery
cargo run --locked -p blackshark-ctl -- monitor
```

Both status commands should report the same fields and types. When the headset is disconnected and the daemon is reachable, they should still succeed with `"connected": false`. Use Ctrl+C to exit the monitor.

To test the source daemon, build it first with `cargo build --locked -p blacksharkd`. Use a paired dongle with the udev rule installed. Identify any current owner with `busctl --user status net.blackshark1` and record how it was launched. Stop the packaged service with `systemctl --user stop blacksharkd.service` if it owns the name. For a foreground daemon or another user unit, stop it through the terminal or unit that launched it. Run the new daemon as your regular user on the normal session bus. [Installation guide](installation.md)

```bash
RUST_LOG=blacksharkd=debug,blackshark_device=debug cargo run --locked -p blacksharkd
```

Startup and reconnect apply the preferences from your usual config. Run the CLI commands in another terminal. If testing sleep and wake, leave the dongle plugged in, observe disconnect and reconnect, and record the headset edition and firmware. Finish with Ctrl+C, then relaunch the previous daemon through its original terminal or unit if it was running before the test.

## Validate a release archive

The `.github/workflows/release.yml` workflow runs the checks on Ubuntu 24.04, builds the four executables for `x86_64-unknown-linux-gnu`, and packages them with the installer, guides, and support files. It publishes only after the archive passes a runtime check in a clean Ubuntu 24.04 container.

To rerun that check with a workflow-produced archive, use a device-isolated Ubuntu 24.04 container without `/dev/hidraw*`. Install `binutils`, `dbus-daemon`, `libfontconfig1`, `libudev1`, and Python 3 in the container. Run from the checkout root with the archive under `artifacts/` and set `tag` to its actual version.

```bash
tag=vX.Y.Z
python3 tests/check_release.py "artifacts/blackshark-ctl-${tag}-x86_64-unknown-linux-gnu.tar.gz" "$tag"
```

The checker verifies bundle contents, executable permissions, shell syntax, architecture, a maximum required glibc version of 2.39, runtime library resolution, and daemon and CLI versions. It also checks both CLI status spellings with the unpacked daemon on a private session bus using a temporary config.

For version bumps, preview with `cargo release patch` (or `minor` or `major`), then add `--execute` to apply the reviewed bump and create the local `vX.Y.Z` tag. The workspace's `release.toml` disables automatic pushing and crates.io publishing. Review the commit, lockfile, and tag before pushing. Pushing the tag triggers the release workflow. [cargo-release documentation](https://github.com/crate-ci/cargo-release)
