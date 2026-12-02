"""Verify the x86-64 release from an Ubuntu 24.04 runtime environment."""

import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path


PROGRAMS = ("blacksharkd", "blackshark-ctl", "blackshark-tray", "blackshark-gui")
GLIBC_CEILING = (2, 39, 0)
RUNTIME_LINK_FAILURE = re.compile(r"\bnot found\b")
ENVIRONMENT = os.environ | {"LC_ALL": "C"}
PRIVATE_BUS = """<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>"""


def command(*args):
    result = subprocess.run(args, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True, env=ENVIRONMENT)
    return result.stdout.strip()


def require_no_hidraw():
    if next(Path("/dev").glob("hidraw*"), None) is not None:
        raise ValueError("Refusing to start the release daemon while /dev/hidraw* exists. Use a device-isolated container.")


def private_daemon_smoke(bundle):
    require_no_hidraw()
    with tempfile.TemporaryDirectory(prefix="blackshark-release-config-") as config, tempfile.TemporaryFile(mode="w+") as log:
        environment = ENVIRONMENT | {"XDG_CONFIG_HOME": config}
        daemon = subprocess.Popen([str(bundle / "blacksharkd")], stdout=log, stderr=subprocess.STDOUT, env=environment)
        try:
            cli = str(bundle / "blackshark-ctl")
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and daemon.poll() is None:
                try:
                    status = subprocess.run([cli, "status"], capture_output=True, text=True, env=environment, timeout=1)
                except subprocess.TimeoutExpired:
                    continue
                if status.returncode == 0:
                    break
                time.sleep(0.1)
            else:
                log.seek(0)
                raise ValueError(f"The release daemon did not answer on the private bus\n{log.read().strip()}")

            explicit = subprocess.run([cli, "status", "--json"], capture_output=True, text=True, env=environment, timeout=2)
            if explicit.returncode != 0:
                raise ValueError(f"Explicit JSON status failed\n{explicit.stderr.strip()}")
            if status.stdout != explicit.stdout or json.loads(status.stdout).get("connected") is not False:
                raise ValueError(f"Expected identical disconnected JSON from both status commands\n{status.stdout}{explicit.stdout}")
            print("Both CLI status spellings return identical disconnected JSON from the unpacked daemon")
        finally:
            if daemon.poll() is None:
                daemon.terminate()
            try:
                daemon.wait(timeout=3)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()


def check_bundle(archive, tag):
    bundle_name = f"blackshark-ctl-{tag}-x86_64-unknown-linux-gnu"
    if archive.name != bundle_name + ".tar.gz" or not tag.startswith("v"):
        raise ValueError(f"Expected a release archive named {bundle_name}.tar.gz for a v-prefixed tag")

    with tempfile.TemporaryDirectory(prefix="blackshark-release-") as stage:
        with tarfile.open(archive, "r:gz") as packaged:
            packaged.extractall(stage, filter="data")
        bundle = Path(stage) / bundle_name
        for name in (
            "README.md", "LICENSE", "pkg/blacksharkd.service", "pkg/99-blackshark.rules",
            "pkg/layout.sh", "pkg/cargo-executables.py", "pkg/blackshark-gui.desktop",
            "pkg/blackshark-tray.desktop",
            "assets/Device_page.png", "assets/tray_icon.png", "docs/cli.md", "docs/desktop.md",
            "docs/development.md", "docs/installation.md", "docs/kernel-module.md", "docs/troubleshooting.md",
        ):
            if not (bundle / name).is_file():
                raise ValueError(f"Missing release file {name}")
        for name in ("install.sh", "uninstall.sh", "pkg/diagnose.sh", *PROGRAMS):
            file = bundle / name
            if not file.is_file() or file.stat().st_mode & 0o111 != 0o111:
                raise ValueError(f"Missing executable permissions for {name}")
        for name in ("install.sh", "uninstall.sh", "pkg/diagnose.sh", "pkg/layout.sh"):
            command("bash", "-n", str(bundle / name))

        for name in PROGRAMS:
            program = str(bundle / name)
            header = command("readelf", "-hW", program)
            if "ELF64" not in header or "Advanced Micro Devices X86-64" not in header:
                raise ValueError(f"{name} is not an x86-64 ELF executable")
            versions = command("readelf", "--version-info", "--wide", program)
            required = [
                (int(major), int(minor), int(patch or 0))
                for major, minor, patch in re.findall(r"\bGLIBC_(\d+)\.(\d+)(?:\.(\d+))?\b", versions)
            ]
            if not required or max(required) > GLIBC_CEILING:
                raise ValueError(f"{name} exceeds the glibc ABI ceiling or lacks version metadata: {sorted(set(required))}")
            linkage = command("ldd", "-v", program)
            if RUNTIME_LINK_FAILURE.search(linkage):
                raise ValueError(f"Runtime library missing for {name}\n{linkage}")
            print(f"{name}: x86-64, requires glibc {'.'.join(map(str, max(required)))}, runtime libraries resolved")

        for name in ("blacksharkd", "blackshark-ctl"):
            expected = f"{name} {tag[1:]}"
            reported = command(str(bundle / name), "--version")
            if reported != expected:
                raise ValueError(f"Expected {expected!r}, got {reported!r}")
            print(reported)

        bus_config = Path(stage) / "session.conf"
        bus_config.write_text(PRIVATE_BUS)
        private_bus = ["dbus-run-session", f"--config-file={bus_config}", "--"]
        no_daemon = subprocess.run(
            private_bus + [str(bundle / "blackshark-ctl"), "status", "--json"],
            text=True,
            capture_output=True,
            env=ENVIRONMENT,
            timeout=10,
        )
        if no_daemon.returncode == 0 or no_daemon.stdout or "cannot reach blacksharkd" not in no_daemon.stderr:
            raise ValueError(f"Unexpected status without a session daemon\n{no_daemon.stdout}{no_daemon.stderr}")
        print("CLI status reports an unreachable daemon on a private session bus")

        require_no_hidraw()
        driver = Path(__file__).resolve()
        checked = subprocess.run(
            private_bus + [sys.executable, str(driver), "--private-daemon-smoke", str(bundle)],
            capture_output=True,
            text=True,
            env=ENVIRONMENT,
            timeout=20,
        )
        if checked.returncode != 0:
            raise ValueError(f"Private daemon smoke failed\n{checked.stdout}{checked.stderr}")
        print(checked.stdout, end="")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(f"Usage: {sys.argv[0]} <archive.tar.gz> <vX.Y.Z>")
    try:
        if sys.argv[1] == "--private-daemon-smoke":
            private_daemon_smoke(Path(sys.argv[2]))
        else:
            check_bundle(Path(sys.argv[1]), sys.argv[2])
    except subprocess.CalledProcessError as error:
        sys.exit(error.stdout or str(error))
    except (OSError, ValueError, subprocess.TimeoutExpired, tarfile.TarError) as error:
        sys.exit(str(error))
