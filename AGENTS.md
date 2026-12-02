# Repository Guidelines

## Project Structure & Module Organization

- `crates/protocol` defines HID reports and headset commands. `crates/device` handles dongle discovery and HID I/O.
- `crates/blacksharkd` owns the HID connection, persists settings, and exposes the session D-Bus API. Keep its interface in sync with the typed proxy in `crates/blackshark-client`.
- `crates/blackshark-ctl`, `crates/blackshark-tray`, and `crates/blackshark-gui` are the front ends. The Slint layout is in `crates/blackshark-gui/ui/main.slint`.
- `pkg/` contains service integration, desktop entries, and diagnostics. `assets/` holds README images. `kernel/` contains a separate PC-only C module for battery reporting.

## Build, Test, and Development Commands

Use stable Rust 1.95 or newer with `rustfmt` and `clippy`. On Debian or Ubuntu, install `libfontconfig-dev libxkbcommon-dev libdbus-1-dev libudev-dev pkg-config`, plus `dbus-daemon` and Python 3 for tests.

- `cargo build --locked --workspace` builds the Rust workspace.
- `cargo fmt --all -- --check` checks formatting. Run `cargo fmt --all` to apply it.
- `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` runs the workspace lints.
- `cargo test --locked --workspace` runs the Rust tests. `python3 tests/packaging.py` exercises setup and uninstall in isolated fixtures.
- For a hardware smoke test, stop the running daemon, start `cargo run --locked -p blacksharkd` in a Linux session with the udev rule, and run `cargo run --locked -p blackshark-ctl -- status` in another terminal.
- `(cd kernel && make)` builds the kernel module with LLVM and matching kernel headers.

## Coding Style & Naming Conventions

Follow rustfmt and Rust 2021 conventions. Use four spaces, `snake_case` for functions and modules, `PascalCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Preserve tab indentation in kernel C. Keep new HID commands in `protocol` and route hardware access through the daemon.

## Testing Guidelines

Put unit tests next to the code in `#[cfg(test)]` modules and use descriptive names such as `encodes_sidetone_level`. Private D-Bus tests live in the client and CLI crates’ `tests/` directories. The workspace has no coverage threshold. For HID changes, smoke-test the affected command and reconnect behavior when hardware is available. Record the edition and firmware tested.

## Commit & Pull Request Guidelines

Use short, imperative Conventional Commit subjects, following examples such as `fix(cli): distinguish daemon unreachable from headset not responding`. Target `master`. Describe the change and how you verified it, link related issues, and attach screenshots for visible GUI or tray changes.
