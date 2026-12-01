use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use blackshark_client::{headset_proxy_for_owner, observe_headset, HeadsetObserver, HeadsetState};
use tokio::sync::Notify;
use tokio::time::timeout;
use zbus::{connection::Builder, Connection, Variant};

const NAME: &str = "net.blackshark1";
const PATH: &str = "/net/blackshark1/Headset";
const INTERFACE: &str = "net.blackshark1.Headset";

struct Bus {
    process: Child,
    address: String,
}

impl Bus {
    fn new() -> Self {
        let process = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("install dbus-daemon to run the observer test");
        let mut bus = Self {
            process,
            address: String::new(),
        };
        BufReader::new(bus.process.stdout.take().unwrap())
            .read_line(&mut bus.address)
            .unwrap();
        assert!(!bus.address.trim().is_empty());
        bus
    }

    fn builder(&self) -> Builder<'_> {
        Builder::address(self.address.trim())
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct LegacyHeadset {
    sidetone: Arc<AtomicU8>,
}

#[zbus::interface(name = "net.blackshark1.Headset")]
impl LegacyHeadset {
    #[zbus(property)]
    fn connected(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn battery_percentage(&self) -> u8 {
        84
    }

    #[zbus(property)]
    fn sidetone(&self) -> u8 {
        self.sidetone.load(Ordering::Relaxed)
    }

    fn set_sidetone(&self, level: u8) {
        self.sidetone.store(level, Ordering::Relaxed);
    }
}

struct CurrentHeadset {
    sidetone: Arc<AtomicU8>,
}

struct DelayedHeadset {
    reading: Arc<Notify>,
    finish: Arc<Notify>,
}

#[zbus::interface(name = "net.blackshark1.Headset")]
impl DelayedHeadset {
    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.reading.notify_one();
        self.finish.notified().await;
        true
    }

    #[zbus(property)]
    fn battery_percentage(&self) -> u8 {
        84
    }
}

#[zbus::interface(name = "net.blackshark1.Headset")]
impl CurrentHeadset {
    #[zbus(property)]
    fn connected(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn battery_percentage(&self) -> u8 {
        25
    }

    #[zbus(property)]
    fn charging(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn sidetone(&self) -> u8 {
        self.sidetone.load(Ordering::Relaxed)
    }

    fn set_sidetone(&self, level: u8) {
        self.sidetone.store(level, Ordering::Relaxed);
    }
}

async fn next(observer: &mut HeadsetObserver) -> HeadsetState {
    timeout(Duration::from_secs(5), observer.next())
        .await
        .expect("observer did not receive an update")
        .expect("observer stream ended")
        .expect("observer returned a bus error")
}

async fn battery_changed(connection: &Connection, percentage: u8, charging: bool) {
    connection
        .emit_signal(
            None::<&str>,
            PATH,
            INTERFACE,
            "BatteryChanged",
            &(percentage, charging),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn follows_daemon_ownership_and_resets_to_replacement_snapshot() {
    let bus = Bus::new();
    let client = bus.builder().build().await.unwrap();
    let mut observer = observe_headset(&client).await.unwrap();
    assert_eq!(next(&mut observer).await, HeadsetState::default());

    let legacy_sidetone = Arc::new(AtomicU8::new(3));
    let legacy = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            LegacyHeadset {
                sidetone: legacy_sidetone.clone(),
            },
        )
        .build()
        .await
        .unwrap();
    let attached = next(&mut observer).await;
    assert!(attached.connected);
    assert_eq!(attached.sidetone, 3);
    assert!(!attached.charging);
    let legacy_owner = attached.owner.unwrap();

    battery_changed(&legacy, 84, true).await;
    let charging = next(&mut observer).await;
    assert!(charging.charging);
    assert_eq!(charging.battery_percentage, 84);

    legacy.release_name(NAME).await.unwrap();
    assert_eq!(next(&mut observer).await, HeadsetState::default());

    let current_sidetone = Arc::new(AtomicU8::new(7));
    let current = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            CurrentHeadset {
                sidetone: current_sidetone.clone(),
            },
        )
        .build()
        .await
        .unwrap();
    let replacement = next(&mut observer).await;
    assert_ne!(replacement.owner.as_ref(), Some(&legacy_owner));
    assert!(!replacement.connected);
    assert!(!replacement.charging);
    assert_eq!(replacement.sidetone, 7);
    assert_eq!(replacement.battery_percentage, 25);

    battery_changed(&legacy, 99, true).await;
    current
        .emit_signal(
            None::<&str>,
            PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(
                INTERFACE,
                HashMap::from([("Charging", Variant::from(true))]),
                Vec::<&str>::new(),
            ),
        )
        .await
        .unwrap();
    let updated = next(&mut observer).await;
    assert_eq!(updated.owner, replacement.owner);
    assert!(updated.charging);
    assert_eq!(updated.battery_percentage, 25);

    let pinned = headset_proxy_for_owner(&client, &legacy_owner)
        .await
        .unwrap();
    pinned.set_sidetone(9).await.unwrap();
    assert_eq!(legacy_sidetone.load(Ordering::Relaxed), 9);
    assert_eq!(current_sidetone.load(Ordering::Relaxed), 7);
}

#[tokio::test]
async fn rechecks_ownership_after_reading_the_initial_state() {
    let bus = Bus::new();
    let reading = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let old = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            DelayedHeadset {
                reading: reading.clone(),
                finish: finish.clone(),
            },
        )
        .build()
        .await
        .unwrap();
    let client = bus.builder().build().await.unwrap();
    let mut observer = observe_headset(&client).await.unwrap();
    let first = tokio::spawn(async move { next(&mut observer).await });
    timeout(Duration::from_secs(5), reading.notified())
        .await
        .expect("the first daemon did not receive GetAll");

    old.release_name(NAME).await.unwrap();
    let current = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            CurrentHeadset {
                sidetone: Arc::new(AtomicU8::new(7)),
            },
        )
        .build()
        .await
        .unwrap();
    finish.notify_one();

    let state = first.await.unwrap();
    assert_eq!(
        state.owner.unwrap().as_str(),
        current.unique_name().unwrap().as_str()
    );
    assert!(!state.connected);
    assert_eq!(state.sidetone, 7);
}

#[tokio::test]
async fn keeps_legacy_charging_signal_received_during_initial_snapshot() {
    let bus = Bus::new();
    let reading = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let daemon = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            DelayedHeadset {
                reading: reading.clone(),
                finish: finish.clone(),
            },
        )
        .build()
        .await
        .unwrap();
    let client = bus.builder().build().await.unwrap();
    let mut observer = observe_headset(&client).await.unwrap();
    let observations = tokio::spawn(async move {
        let initial = next(&mut observer).await;
        let subsequent = next(&mut observer).await;
        (initial, subsequent)
    });
    timeout(Duration::from_secs(5), reading.notified())
        .await
        .expect("the daemon did not receive GetAll");
    battery_changed(&daemon, 83, true).await;
    finish.notify_one();

    let (initial, subsequent) = observations.await.unwrap();
    assert_eq!(initial.battery_percentage, 84);
    assert!(!initial.charging);
    assert_eq!(subsequent.battery_percentage, 84);
    assert!(subsequent.charging);
}

#[tokio::test]
async fn clears_old_state_before_a_stalled_replacement_and_recovers() {
    let bus = Bus::new();
    let old = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            LegacyHeadset {
                sidetone: Arc::new(AtomicU8::new(3)),
            },
        )
        .build()
        .await
        .unwrap();
    let client = bus.builder().build().await.unwrap();
    let mut observer = observe_headset(&client).await.unwrap();
    assert_eq!(next(&mut observer).await.sidetone, 3);

    old.release_name(NAME).await.unwrap();
    let reading = Arc::new(Notify::new());
    let stalled = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            DelayedHeadset {
                reading: reading.clone(),
                finish: Arc::new(Notify::new()),
            },
        )
        .build()
        .await
        .unwrap();
    assert_eq!(next(&mut observer).await, HeadsetState::default());
    let recovered = tokio::spawn(async move { next(&mut observer).await });
    timeout(Duration::from_secs(5), reading.notified())
        .await
        .expect("the stalled daemon did not receive GetAll");

    stalled.release_name(NAME).await.unwrap();
    let current = bus
        .builder()
        .name(NAME)
        .serve_at(
            PATH,
            CurrentHeadset {
                sidetone: Arc::new(AtomicU8::new(7)),
            },
        )
        .build()
        .await
        .unwrap();
    let state = recovered.await.unwrap();
    assert_eq!(
        state.owner.unwrap().as_str(),
        current.unique_name().unwrap().as_str()
    );
    assert_eq!(state.sidetone, 7);
}
