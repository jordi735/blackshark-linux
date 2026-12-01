use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;
use zbus::{connection::Builder, object_server::SignalEmitter, Connection};

const SERVICE: &str = "net.blackshark1";
const PATH: &str = "/net/blackshark1/Headset";
const TIMEOUT: Duration = Duration::from_secs(8);

struct SessionBus {
    address: String,
    _daemon: Child,
    _directory: tempfile::TempDir,
}

impl SessionBus {
    async fn start() -> Self {
        // A private bus with no service activation directories keeps the tests
        // independent of local D-Bus configuration and installed BlackShark services.
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let config = directory.path().join("dbus.conf");
        let socket = directory.path().join("bus");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig>
                  <type>session</type>
                  <listen>unix:path={}</listen>
                  <auth>EXTERNAL</auth>
                  <policy context="default">
                    <allow send_destination="*"/>
                    <allow receive_sender="*"/>
                    <allow own="*"/>
                  </policy>
                </busconfig>"#,
                socket.display()
            ),
        )
        .unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg("--config-file")
            .arg(config)
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("dbus-daemon is required for the CLI integration tests");
        let mut addresses = BufReader::new(daemon.stdout.take().unwrap()).lines();
        let address = timeout(TIMEOUT, addresses.next_line())
            .await
            .expect("dbus-daemon did not publish an address in time")
            .unwrap()
            .expect("dbus-daemon exited without publishing an address");
        Self {
            address,
            _daemon: daemon,
            _directory: directory,
        }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_blackshark-ctl"));
        command
            .args(args)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        timeout(TIMEOUT, self.cli(args).output())
            .await
            .unwrap_or_else(|_| panic!("blackshark-ctl {args:?} timed out"))
            .unwrap()
    }

    async fn serve(&self, headset: FakeHeadset) -> Connection {
        let connection = Builder::address(self.address.as_str())
            .serve_at(PATH, headset)
            .name(SERVICE)
            .build();
        timeout(TIMEOUT, connection).await.unwrap().unwrap()
    }
}

struct FakeHeadset {
    connected: bool,
    battery: u8,
    sidetone: u8,
    charging: AtomicBool,
}

impl FakeHeadset {
    fn new(connected: bool, battery: u8, sidetone: u8) -> Self {
        Self {
            connected,
            battery,
            sidetone,
            charging: AtomicBool::new(false),
        }
    }
}

#[zbus::interface(name = "net.blackshark1.Headset")]
impl FakeHeadset {
    #[zbus(property)]
    fn connected(&self) -> bool {
        self.connected
    }

    #[zbus(property)]
    fn battery_percentage(&self) -> u8 {
        self.battery
    }

    #[zbus(property)]
    fn charging(&self) -> bool {
        self.charging.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn sidetone(&self) -> u8 {
        self.sidetone
    }

    #[zbus(property)]
    fn eq_preset(&self) -> u8 {
        4
    }

    #[zbus(property)]
    fn anc_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn anc_level(&self) -> u8 {
        3
    }

    #[zbus(property)]
    fn power_savings_minutes(&self) -> u8 {
        15
    }

    #[zbus(property)]
    fn firmware_version(&self) -> &str {
        "1.4.4"
    }

    #[zbus(signal)]
    async fn battery_changed(
        emitter: &SignalEmitter<'_>,
        percentage: u8,
        charging: bool,
    ) -> zbus::Result<()>;
}

fn status_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn disconnected_status_aliases_report_the_same_cached_fields() {
    let bus = SessionBus::start().await;
    let _service = bus.serve(FakeHeadset::new(false, 37, 2)).await;

    let status = status_json(bus.run(&["status"]).await);
    let explicit = status_json(bus.run(&["status", "--json"]).await);
    assert_eq!(explicit, status);
    assert_eq!(
        status,
        json!({
            "connected": false,
            "battery_percentage": 37,
            "eq_preset": 4,
            "sidetone": 2,
            "anc_enabled": true,
            "anc_level": 3,
            "power_savings_minutes": 15,
            "firmware_version": "1.4.4",
        })
    );
}

#[tokio::test]
async fn status_reports_when_the_daemon_is_missing() {
    let bus = SessionBus::start().await;
    let output = bus.run(&["status"]).await;

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot reach blacksharkd on the session bus"),
        "unexpected status error: {stderr}"
    );
}

async fn expect_monitor_line(lines: &mut Lines<BufReader<ChildStdout>>, expected: &str) {
    let mut seen = Vec::new();
    let found = timeout(TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line == expected {
                return true;
            }
            seen.push(line);
        }
        false
    })
    .await;
    assert!(
        matches!(found, Ok(true)),
        "expected monitor line {expected:?}; received {seen:?}"
    );
}

#[tokio::test]
async fn monitor_tracks_daemon_replacement_and_charging_at_the_same_percentage() {
    let bus = SessionBus::start().await;
    let mut monitor = bus
        .cli(&["monitor"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(monitor.stdout.take().unwrap()).lines();

    expect_monitor_line(&mut lines, "disconnected").await;
    let old = bus.serve(FakeHeadset::new(true, 51, 3)).await;
    expect_monitor_line(
        &mut lines,
        "connected  battery=51% charging=false sidetone=3",
    )
    .await;

    timeout(TIMEOUT, async {
        let interface = old
            .object_server()
            .interface::<_, FakeHeadset>(PATH)
            .await
            .unwrap();
        let headset = interface.get().await;
        headset.charging.store(true, Ordering::Relaxed);
        headset
            .charging_changed(interface.signal_emitter())
            .await
            .unwrap();
        FakeHeadset::battery_changed(interface.signal_emitter(), 51, true)
            .await
            .unwrap();
    })
    .await
    .unwrap();
    expect_monitor_line(&mut lines, "battery_changed  percentage=51  charging=true").await;

    // Keep the old connection alive after it loses the well-known name.
    assert!(timeout(TIMEOUT, old.release_name(SERVICE))
        .await
        .unwrap()
        .unwrap());
    expect_monitor_line(&mut lines, "disconnected").await;

    // The replacement publishes no signal. Monitor must read its initial cached state.
    let _replacement = bus.serve(FakeHeadset::new(true, 83, 8)).await;
    expect_monitor_line(
        &mut lines,
        "connected  battery=83% charging=false sidetone=8",
    )
    .await;
    timeout(TIMEOUT, monitor.kill()).await.unwrap().unwrap();
}
