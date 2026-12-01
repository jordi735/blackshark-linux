"""Exercise the packaging scripts without real hardware or service management."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO = Path(__file__).resolve().parents[1]
PROGRAMS = ("blacksharkd", "blackshark-ctl", "blackshark-tray", "blackshark-gui")
PROGRAMS_WIZARD = "y\nn\ny\ny\ny\n"
GRUB_ONLY_WIZARD = "n\ny\ny\n"
XBOX_GRUB_DROPIN = (
    'GRUB_CMDLINE_LINUX_DEFAULT="${GRUB_CMDLINE_LINUX_DEFAULT:+$GRUB_CMDLINE_LINUX_DEFAULT }'
    'usbcore.quirks=1532:0a55:r"\n'
)
MOCKS = r"""
record() { printf '%s\n' "$*" >> "$BLACKSHARK_TEST_ROOT/calls"; }
rustc() { printf 'host: x86_64-unknown-linux-gnu\n'; }
cargo() {
    record "cargo $*"
    case "$1" in
        build)
            local output="$BLACKSHARK_TEST_TARGET/x86_64-unknown-linux-gnu/release"
            mkdir -p -- "$output"
            for name in blacksharkd blackshark-ctl blackshark-tray blackshark-gui; do
                printf '%s\n' "$BLACKSHARK_TEST_BUILD" > "$output/$name"
                chmod 755 -- "$output/$name"
                python3 -c 'import json, sys; print(json.dumps({"reason": "compiler-artifact", "target": {"name": sys.argv[1], "kind": ["bin"]}, "executable": sys.argv[2]}))' "$name" "$output/$name"
            done
            ;;
        *) return 2 ;;
    esac
}
systemctl() {
    record "systemctl $*"
    case "$*" in
        '--user is-enabled --quiet blacksharkd.service')
            [[ "${BLACKSHARK_TEST_AUTOSTART_ENABLED:-no}" == yes ]]
            return
            ;;
        *--property=FragmentPath*) printf '%s\n' "${BLACKSHARK_TEST_FRAGMENT:-$XDG_CONFIG_HOME/systemd/user/blacksharkd.service}" ;;
        *--property=MainPID*) printf '1000\n' ;;
    esac
    return 0
}
udevadm() { record "udevadm $*"; }
update-grub() {
    if [[ "${BLACKSHARK_TEST_GRUB_UPDATE_FAIL:-}" == yes ]]; then
        return 1
    fi
    (
        source "$BLACKSHARK_TEST_ROOT/grub/default"
        dropin="$BLACKSHARK_TEST_ROOT/grub/default.d/60-blackshark-xbox.cfg"
        [[ ! -f "$dropin" ]] || source "$dropin"
        printf 'linux /vmlinuz %s\n' "$GRUB_CMDLINE_LINUX_DEFAULT" > "$BLACKSHARK_TEST_ROOT/grub/grub.cfg"
    )
}
grub-script-check() {
    [[ "$1" == "$BLACKSHARK_TEST_ROOT/grub/grub.cfg" && -r "$1" ]] || return 2
    [[ "${BLACKSHARK_TEST_GRUB_CHECK_FAIL:-}" != yes ]]
}
sudo() {
    record "sudo $*"
    [[ "${BLACKSHARK_TEST_DENY_SUDO:-}" != yes ]] || return 1
    case "$1" in
        install|rm)
            case "${@: -1}" in
                "$BLACKSHARK_TEST_ROOT/udev/99-blackshark.rules") ;;
                "$BLACKSHARK_TEST_ROOT/grub/default.d/60-blackshark-xbox.cfg") [[ "$1" == rm ]] || return 2 ;;
                *) return 2 ;;
            esac
            command "$@"
            ;;
        tee)
            [[ "${@: -1}" == "$BLACKSHARK_TEST_ROOT/grub/default.d/60-blackshark-xbox.cfg" ]] || return 2
            command "$@"
            ;;
        grep)
            [[ "${@: -1}" == "$BLACKSHARK_TEST_ROOT/grub/grub.cfg" ]] || return 2
            command "$@"
            ;;
        udevadm|update-grub|grub-script-check) "$@" ;;
        *) return 2 ;;
    esac
}
busctl() {
    record "busctl $*"
    case "$*" in
        *GetConnectionUnixProcessID*)
            if [[ "${BLACKSHARK_TEST_REACQUIRED:-}" == true ]] && grep -q '^systemctl --user stop ' "$BLACKSHARK_TEST_ROOT/calls"; then
                printf 'u 2000\n'
            else
                printf 'u %s\n' "${BLACKSHARK_TEST_OWNER:-1000}"
            fi
            ;;
        *NameHasOwner*) printf 'b %s\n' "${BLACKSHARK_TEST_REACQUIRED:-false}" ;;
    esac
}
timeout() { record "timeout $*"; return "${BLACKSHARK_TEST_TIMEOUT_STATUS:-124}"; }
pkill() { record "unexpected process kill $*"; return 2; }
lsusb() { :; }
pactl() { :; }
journalctl() { :; }
blackshark-ctl() { printf 'fixture blackshark-ctl\n'; }
"""


class PackagingTests(unittest.TestCase):
    def setUp(self):
        stage = tempfile.TemporaryDirectory(prefix="blackshark-packaging-")
        self.addCleanup(stage.cleanup)
        self.root = Path(stage.name)
        self.bundle = self.root / "bundle"
        self.bundle.mkdir()
        self.user = self.root / "user"
        self.config = self.root / "configuration"
        self.data = self.root / "data"
        self.rule = self.root / "udev" / "99-blackshark.rules"
        self.rule.parent.mkdir()
        self.unit = self.config / "systemd/user/blacksharkd.service"
        self.settings = self.config / "blackshark/config.toml"
        self.bin_path = self.user / ".local/bin"
        self.target = self.root / "cargo output with spaces"
        self.calls = self.root / "calls"
        self.calls.touch()
        self.grub_defaults = self.root / "grub/default"
        self.grub_dropins = self.root / "grub/default.d"
        self.grub_config = self.root / "grub/grub.cfg"
        self.xbox_dropin = self.grub_dropins / "60-blackshark-xbox.cfg"
        self.kernel_cmdline = self.root / "cmdline"
        self.grub_dropins.mkdir(parents=True)
        self.grub_defaults.write_text('GRUB_CMDLINE_LINUX_DEFAULT="quiet splash"\n')
        self.grub_config.write_text("linux /vmlinuz quiet splash\n")
        self.kernel_cmdline.write_text("quiet splash\n")

        shutil.copytree(REPO / "pkg", self.bundle / "pkg")
        for name in ("install.sh", "uninstall.sh"):
            shutil.copy2(REPO / name, self.bundle / name)
        installer = self.bundle / "install.sh"
        installer.write_text(
            installer.read_text()
            .replace("grub_defaults=/etc/default/grub", 'grub_defaults="$BLACKSHARK_TEST_ROOT/grub/default"')
            .replace("grub_dropins=/etc/default/grub.d", 'grub_dropins="$BLACKSHARK_TEST_ROOT/grub/default.d"')
            .replace("grub_config=/boot/grub/grub.cfg", 'grub_config="$BLACKSHARK_TEST_ROOT/grub/grub.cfg"')
            .replace("kernel_cmdline=/proc/cmdline", 'kernel_cmdline="$BLACKSHARK_TEST_ROOT/cmdline"'),
        )
        layout = self.bundle / "pkg/layout.sh"
        layout.write_text(
            layout.read_text()
            .replace("$HOME", "$BLACKSHARK_TEST_HOME")
            .replace("udev_dir=/etc/udev/rules.d", 'udev_dir="$BLACKSHARK_TEST_ROOT/udev"')
            .replace("hidraw_dir=/sys/class/hidraw", 'hidraw_dir="$BLACKSHARK_TEST_ROOT/hidraw"')
            .replace("device_dir=/dev", 'device_dir="$BLACKSHARK_TEST_ROOT/dev"'),
        )
        mocks = self.root / "mocks"
        mocks.write_text(MOCKS)
        self.env = os.environ | {
            "BASH_ENV": str(mocks),
            "BLACKSHARK_TEST_ROOT": str(self.root),
            "BLACKSHARK_TEST_HOME": str(self.user),
            "BLACKSHARK_TEST_TARGET": str(self.target),
            "BLACKSHARK_TEST_BUILD": "first build",
            "XDG_CONFIG_HOME": str(self.config),
            "XDG_DATA_HOME": str(self.data),
        }
        for name in PROGRAMS:
            executable = self.bundle / name
            executable.write_text("packaged build\n")
            executable.chmod(0o755)

    def execute(self, script, *args, answers=None, **overrides):
        if script == "install.sh":
            contents = (self.bundle / script).read_text()
            for name in ("grub_defaults", "grub_dropins", "grub_config", "kernel_cmdline"):
                self.assertIn(f'{name}="$BLACKSHARK_TEST_ROOT/', contents, f"Fixture does not redirect {name}")
            if answers is None:
                answers = PROGRAMS_WIZARD
        return subprocess.run(
            ["bash", str(self.bundle / script), *args],
            cwd=self.root,
            env=self.env | overrides,
            input=answers,
            text=True,
            capture_output=True,
            timeout=10,
        )

    def assert_completed(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def usb_fixture(self, node, vendor, product):
        device = self.root / "usb" / node
        interface = device / "interface"
        syspath = interface / "hid" / "hidraw" / node
        syspath.mkdir(parents=True)
        (device / "idVendor").write_text(vendor + "\n")
        (device / "idProduct").write_text(product + "\n")
        (interface / "bInterfaceNumber").write_text("05\n")
        (self.root / "hidraw").mkdir(exist_ok=True)
        (self.root / "hidraw" / node).symlink_to(syspath)
        (self.root / "dev").mkdir(exist_ok=True)
        (self.root / "dev" / node).touch()
        return syspath

    def test_source_reinstall_rebuilds_and_uses_cargo_output_directory(self):
        (self.bundle / "Cargo.toml").touch()
        self.assert_completed(self.execute("install.sh"))
        self.assertEqual((self.bin_path / "blacksharkd").read_text(), "first build\n")
        self.assert_completed(
            self.execute("install.sh", BLACKSHARK_TEST_BUILD="second build", BLACKSHARK_TEST_TARGET="relative output"),
        )
        self.assertEqual((self.bin_path / "blacksharkd").read_text(), "second build\n")
        self.assertEqual(self.calls.read_text().count("cargo build --locked"), 2)
        self.assertEqual(self.calls.read_text().count("--message-format=json-render-diagnostics"), 2)
        self.assertEqual((self.bundle / "blacksharkd").read_text(), "packaged build\n")
        self.assertTrue(self.unit.exists())

    def test_bundle_triggers_only_matching_nodes_before_service_activation(self):
        selected = self.usb_fixture("hidraw5", "1532", "0a55")
        other = self.usb_fixture("hidraw6", "ffff", "0a55")
        self.assert_completed(self.execute("install.sh"))
        calls = self.calls.read_text()
        self.assertNotIn("cargo", calls)
        self.assertNotIn(str(other), calls)
        trigger = f"udevadm trigger --action=add --settle {selected}"
        self.assertLess(calls.index(trigger), calls.index("systemctl --user enable"))

    def test_denied_udev_setup_does_not_activate_service(self):
        result = self.execute("install.sh", BLACKSHARK_TEST_DENY_SUDO="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.unit.exists())
        self.assertFalse(self.bin_path.exists())
        self.assertNotIn("systemctl", self.calls.read_text())

    def assert_no_app_install(self):
        for normal_install_command in ("systemctl ", "cargo ", "udevadm ", "sudo install "):
            self.assertNotIn(normal_install_command, self.calls.read_text())
        self.assertFalse(self.unit.exists())
        self.assertFalse(self.bin_path.exists())
        self.assertFalse(self.rule.exists())
        self.assertFalse((self.data / "blackshark/installed.sha256").exists())

    def test_xbox_usb_quirk_only_updates_grub(self):
        (self.bundle / "Cargo.toml").touch()
        result = self.execute("install.sh", answers=GRUB_ONLY_WIZARD)
        self.assert_completed(result)
        self.assertEqual(self.xbox_dropin.read_text(), XBOX_GRUB_DROPIN)
        self.assertEqual(self.grub_defaults.read_text(), 'GRUB_CMDLINE_LINUX_DEFAULT="quiet splash"\n')
        self.assertEqual(self.kernel_cmdline.read_text(), "quiet splash\n")
        self.assertEqual(self.grub_config.read_text(), "linux /vmlinuz quiet splash usbcore.quirks=1532:0a55:r\n")
        calls = self.calls.read_text()
        self.assertLess(calls.index("sudo update-grub"), calls.index("sudo grub-script-check"))
        self.assertIn("sudo grep -Eq", calls)
        self.assert_no_app_install()

    def test_xbox_usb_quirk_refuses_existing_quirks_in_defaults_or_active_cmdline(self):
        for config, conflict in (
            (self.grub_defaults, 'GRUB_CMDLINE_LINUX_DEFAULT="quiet usbcore.quirks=1532:0a55:k"\n'),
            (self.grub_dropins / "80-custom.cfg", 'GRUB_CMDLINE_LINUX="usbcore.quirks=046d:c534:k"\n'),
            (self.kernel_cmdline, "quiet usbcore.quirks=046d:c534:k\n"),
        ):
            with self.subTest(path=config.name):
                previous = config.read_text() if config.exists() else None
                config.write_text(conflict)
                result = self.execute("install.sh", answers=GRUB_ONLY_WIZARD)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("usbcore.quirks", result.stderr)
                self.assertFalse(self.xbox_dropin.exists())
                self.assertNotIn("sudo update-grub", self.calls.read_text())
                self.assert_no_app_install()
                if previous is None:
                    config.unlink()
                else:
                    config.write_text(previous)

    def test_xbox_usb_quirk_leaves_customized_dropin_alone(self):
        original = '# Managed outside BlackShark\nGRUB_CMDLINE_LINUX_DEFAULT="quiet"\n'
        self.xbox_dropin.write_text(original)
        result = self.execute("install.sh", answers=GRUB_ONLY_WIZARD)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.xbox_dropin.read_text(), original)
        self.assertNotIn("sudo update-grub", self.calls.read_text())
        self.assert_no_app_install()

    def test_xbox_usb_quirk_rolls_back_a_failed_grub_update_or_check(self):
        for failure in ("BLACKSHARK_TEST_GRUB_UPDATE_FAIL", "BLACKSHARK_TEST_GRUB_CHECK_FAIL"):
            with self.subTest(failure=failure):
                self.calls.write_text("")
                result = self.execute("install.sh", answers=GRUB_ONLY_WIZARD, **{failure: "yes"})
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.xbox_dropin.exists())
                self.assertEqual(self.grub_config.read_text(), "linux /vmlinuz quiet splash\n")
                self.assertIn(f"sudo rm -- {self.xbox_dropin}", self.calls.read_text())
                self.assert_no_app_install()

    def test_xbox_usb_quirk_reuses_known_dropin_and_checks_generated_config(self):
        self.xbox_dropin.write_text(XBOX_GRUB_DROPIN)
        self.assert_completed(self.execute("install.sh", answers=GRUB_ONLY_WIZARD))
        calls = self.calls.read_text()
        self.assertNotIn("sudo tee ", calls)
        self.assertIn("sudo update-grub", calls)
        self.assertIn("sudo grub-script-check", calls)
        self.assertIn("sudo grep -Eq", calls)
        self.assertEqual(self.grub_config.read_text().count("usbcore.quirks=1532:0a55:r"), 1)
        self.assert_no_app_install()

    def test_setup_wizard_declines_changes_at_final_confirmation_or_eof(self):
        (self.bundle / "Cargo.toml").touch()
        for answers, status, message in (
            ("y\ny\ny\ny\nn\n", 0, "Setup canceled."),
            ("y\ny\ny\ny\n", 1, "setup ended before confirmation"),
            ("y\n", 1, "setup ended before confirmation"),
        ):
            with self.subTest(answers=answers):
                result = self.execute("install.sh", answers=answers)
                self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                self.assertIn(message, result.stdout + result.stderr)
                self.assert_no_app_install()
                self.assertFalse(self.xbox_dropin.exists())
                self.assertEqual(self.grub_config.read_text(), "linux /vmlinuz quiet splash\n")
                self.assertNotIn("sudo ", self.calls.read_text())

    def test_setup_wizard_accepts_selecting_neither_action(self):
        result = self.execute("install.sh", answers="n\nn\n")
        self.assert_completed(result)
        self.assertNotIn("Apply these changes?", result.stdout + result.stderr)
        self.assert_no_app_install()
        self.assertFalse(self.xbox_dropin.exists())
        self.assertNotIn("sudo ", self.calls.read_text())

    def test_setup_wizard_installs_programs_without_enabling_or_starting_daemon(self):
        answers = "y\nn\nn\nn\ny\n"
        self.assert_completed(self.execute("install.sh", answers=answers))
        self.assertTrue(self.unit.exists())
        self.assertTrue((self.bin_path / "blacksharkd").exists())
        self.assertTrue(self.rule.exists())
        self.assertFalse(self.xbox_dropin.exists())
        calls = self.calls.read_text()
        self.assertNotIn("systemctl --user enable", calls)
        self.assertNotIn("systemctl --user disable", calls)
        self.assertNotIn("systemctl --user start", calls)
        self.assertNotIn("systemctl --user restart", calls)

        self.calls.write_text("")
        self.assert_completed(self.execute("install.sh", answers=answers, BLACKSHARK_TEST_AUTOSTART_ENABLED="yes"))
        calls = self.calls.read_text()
        self.assertIn("systemctl --user disable blacksharkd.service", calls)
        self.assertNotIn("--now", calls)
        self.assertNotIn("systemctl --user stop", calls)
        self.assertNotIn("systemctl --user start", calls)
        self.assertNotIn("systemctl --user restart", calls)

    def test_setup_wizard_defaults_start_daemon_without_enabling_autostart(self):
        self.assert_completed(self.execute("install.sh", answers="\n\n\n\ny\n"))
        calls = self.calls.read_text()
        self.assertIn("systemctl --user restart blacksharkd.service", calls)
        self.assertNotIn("systemctl --user enable", calls)
        self.assertFalse(self.xbox_dropin.exists())

    def test_uninstall_reports_denial_and_preserves_settings_and_unmanaged_link(self):
        self.assert_completed(self.execute("install.sh"))
        self.settings.parent.mkdir(parents=True)
        self.settings.write_text("sidetone = 5\n")
        external = self.root / "external-binary"
        external.write_text("managed outside the package\n")
        gui = self.bin_path / "blackshark-gui"
        gui.unlink()
        gui.symlink_to(external)
        tray = self.bin_path / "blackshark-tray"
        tray.write_text("replacement outside the package\n")
        autostart = self.config / "autostart/blackshark-tray.desktop"
        autostart.parent.mkdir()
        shutil.copy2(self.bundle / "pkg/blackshark-tray.desktop", autostart)

        result = self.execute("uninstall.sh", BLACKSHARK_TEST_DENY_SUDO="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Uninstall incomplete", result.stderr)
        self.assertTrue(self.rule.exists())
        self.assertTrue(self.unit.exists())
        self.assertTrue(gui.is_symlink())
        self.assertEqual(tray.read_text(), "replacement outside the package\n")
        self.assertTrue(autostart.exists())
        self.assertNotIn("unexpected process kill", self.calls.read_text())

        self.assert_completed(self.execute("uninstall.sh"))
        self.assertFalse(self.unit.exists())
        self.assertFalse(self.rule.exists())
        self.assertTrue(self.settings.exists())
        self.assert_completed(self.execute("uninstall.sh", "--purge"))
        self.assertFalse(self.settings.exists())
        self.assertEqual(external.read_text(), "managed outside the package\n")

    def test_existing_untracked_rule_is_preserved(self):
        shutil.copy2(self.bundle / "pkg/99-blackshark.rules", self.rule)
        self.assert_completed(self.execute("install.sh"))
        self.assertNotIn("sudo install", self.calls.read_text())
        self.assert_completed(self.execute("uninstall.sh"))
        self.assertTrue(self.rule.exists())
        self.assertFalse((self.bin_path / "blacksharkd").exists())

    def test_legacy_uninstall_only_removes_binaries_that_match_the_release(self):
        self.assert_completed(self.execute("install.sh"))
        (self.data / "blackshark/installed.sha256").unlink()
        gui = self.bin_path / "blackshark-gui"
        gui.write_text("replacement outside the package\n")
        self.assert_completed(self.execute("uninstall.sh"))
        self.assertFalse((self.bin_path / "blacksharkd").exists())
        self.assertEqual(gui.read_text(), "replacement outside the package\n")

    def test_passive_diagnostics_respects_usb_ancestry(self):
        self.usb_fixture("hidraw5", "1532", "0a55")
        self.usb_fixture("hidraw6", "ffff", "0a55")
        result = self.execute("pkg/diagnose.sh")
        self.assert_completed(result)
        self.assertIn("hidraw5 (1532:0a55, USB interface 05)", result.stdout)
        self.assertNotIn("hidraw6", result.stdout)
        self.assertNotIn("timeout", self.calls.read_text())
        self.assertNotIn("systemctl --user stop", self.calls.read_text())

    def test_debug_restart_preserves_other_owner_and_restores_packaged_daemon(self):
        self.assert_completed(self.execute("install.sh"))
        self.calls.write_text("")
        result = self.execute("pkg/diagnose.sh", "--debug-restart", BLACKSHARK_TEST_OWNER="2000")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("systemctl --user stop", self.calls.read_text())

        result = self.execute("pkg/diagnose.sh", "--debug-restart", BLACKSHARK_TEST_TIMEOUT_STATUS="7")
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
        calls = self.calls.read_text()
        self.assertLess(calls.index("systemctl --user stop"), calls.index("timeout --kill-after"))
        self.assertLess(calls.index("timeout --kill-after"), calls.index("systemctl --user start"))

    def test_debug_restart_avoids_a_new_bus_owner_after_stop(self):
        self.assert_completed(self.execute("install.sh"))
        self.calls.write_text("")
        result = self.execute("pkg/diagnose.sh", "--debug-restart", BLACKSHARK_TEST_REACQUIRED="true")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("a different daemon owns", result.stderr)
        self.assertNotIn("timeout", self.calls.read_text())
        self.assertNotIn("systemctl --user start", self.calls.read_text())


if __name__ == "__main__":
    unittest.main(verbosity=2)
