use std::borrow::Cow;
mod config;
mod dbus;
mod hid_actor;
mod state;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};
use zbus::connection;
use zbus::fdo::Properties;
use zbus::Variant;

use config::Config;
use hid_actor::HidCommand;
use state::SharedState;

const TICK_INTERVAL: Duration = Duration::from_secs(5);
const DEBOUNCE_INTERVAL: Duration = Duration::from_millis(500);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);
const DBUS_PATH: &str = "/net/blackshark1/Headset";
const DBUS_NAME: &str = "net.blackshark1";

enum ShutdownReason {
    Signal,
    BusClosed,
    ActorExited,
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("blacksharkd {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "blacksharkd=info,blackshark_device=info".into()),
        )
        .init();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "starting blacksharkd (set RUST_LOG=blacksharkd=debug,blackshark_device=debug for protocol detail)"
    );

    // Load config from disk (or create defaults).
    let initial_config = match config::load() {
        Ok(c) => {
            info!(path = %config::config_path().unwrap().display(), "loaded config");
            c
        }
        Err(e) => {
            warn!("could not load config, using defaults: {e}");
            Config::default()
        }
    };

    // The HID actor publishes settings after the headset acknowledges them.
    let (config_tx, config_rx) = watch::channel(initial_config);

    let (cmd_tx, cmd_rx) = mpsc::channel::<HidCommand>(32);
    let (state_tx, state_rx) = watch::channel(SharedState::default());
    let stopping = Arc::new(AtomicBool::new(false));
    let mut interrupt =
        signal(SignalKind::interrupt()).context("failed to register SIGINT handler")?;
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to register SIGTERM handler")?;

    let iface = dbus::HeadsetInterface::new(cmd_tx.clone(), state_rx.clone(), stopping.clone());
    let conn = register_dbus(connection::Builder::session(), iface).await?;
    info!("running on {DBUS_NAME}");

    let actor = hid_actor::spawn(cmd_rx, state_tx, config_tx, stopping.clone());

    // Periodic tick → drives reconnect attempts and battery polling.
    let tick_tx = cmd_tx.clone();
    let tick_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        loop {
            interval.tick().await;
            if tick_tx.send(HidCommand::Tick).await.is_err() {
                break;
            }
        }
    });

    let (finish_save, finish_save_rx) = oneshot::channel();
    let save_task = tokio::spawn(persist_settings(
        config_rx,
        cmd_tx.clone(),
        stopping.clone(),
        finish_save_rx,
        config::save,
    ));

    // Watch state changes and emit D-Bus signals + PropertiesChanged.
    let mut watch_rx = state_rx;
    let conn2 = conn.clone();
    let signal_task = tokio::spawn(async move {
        let mut prev = state::SharedState::default();
        loop {
            if watch_rx.changed().await.is_err() {
                break;
            }
            let state = watch_rx.borrow_and_update().clone();
            let iface_ref = conn2
                .object_server()
                .interface::<_, dbus::HeadsetInterface>(DBUS_PATH)
                .await;
            let Ok(iface_ref) = iface_ref else { continue };
            let ctxt = iface_ref.signal_emitter();

            // Battery signal
            if state.should_emit_battery_changed(&prev) {
                dbus::HeadsetInterface::battery_changed(ctxt, state.battery_pct, state.charging)
                    .await
                    .ok();
            }

            // Emit PropertiesChanged for any state that changed.
            let mut changed: HashMap<&str, Variant<'_>> = HashMap::new();
            if state.connected != prev.connected {
                changed.insert("Connected", Variant::from(state.connected));
            }
            if state.battery_pct != prev.battery_pct {
                changed.insert("BatteryPercentage", Variant::from(state.battery_pct));
            }
            if state.charging != prev.charging {
                changed.insert("Charging", Variant::from(state.charging));
            }
            if state.sidetone != prev.sidetone {
                changed.insert("Sidetone", Variant::from(state.sidetone));
            }
            if state.eq_preset != prev.eq_preset {
                changed.insert("EqPreset", Variant::from(state.eq_preset));
            }
            if state.anc_enabled != prev.anc_enabled {
                changed.insert("AncEnabled", Variant::from(state.anc_enabled));
            }
            if state.anc_level != prev.anc_level {
                changed.insert("AncLevel", Variant::from(state.anc_level));
            }
            if state.power_savings_minutes != prev.power_savings_minutes {
                changed.insert(
                    "PowerSavingsMinutes",
                    Variant::from(state.power_savings_minutes),
                );
            }
            if state.firmware_version != prev.firmware_version {
                changed.insert(
                    "FirmwareVersion",
                    Variant::from(state.firmware_version.as_str()),
                );
            }
            if !changed.is_empty() {
                Properties::properties_changed(
                    ctxt,
                    "net.blackshark1.Headset".try_into().unwrap(),
                    changed,
                    Cow::Borrowed(&[]),
                )
                .await
                .ok();
            }

            prev = state;
        }
    });

    let reason = tokio::select! {
        _ = interrupt.recv() => ShutdownReason::Signal,
        _ = terminate.recv() => ShutdownReason::Signal,
        _ = conn.closed() => ShutdownReason::BusClosed,
        _ = cmd_tx.closed() => ShutdownReason::ActorExited,
    };

    // Keep owning the bus name until the actor has stopped using the device.
    stopping.store(true, Ordering::Release);
    tick_task.abort();
    let _ = tick_task.await;
    // A queued command already wakes the actor if the channel is full.
    let _ = cmd_tx.try_send(HidCommand::Shutdown);
    let actor_result = stop_actor(actor).await;
    let _ = finish_save.send(());
    let save_result = save_task
        .await
        .context("config writer exited unexpectedly")?;
    signal_task.abort();
    let _ = signal_task.await;

    save_result?;
    actor_result?;
    match reason {
        ShutdownReason::Signal => Ok(()),
        ShutdownReason::BusClosed => bail!("session D-Bus connection closed"),
        ShutdownReason::ActorExited => bail!("HID actor exited unexpectedly"),
    }
}

async fn register_dbus(
    builder: connection::Builder<'_>,
    iface: dbus::HeadsetInterface,
) -> Result<zbus::Connection> {
    let result = builder
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .name(DBUS_NAME)
        .serve_at(DBUS_PATH, iface)
        .build()
        .await;
    match result {
        Err(zbus::Error::NameTaken) => bail!("blacksharkd is already running on the session bus"),
        result => result.context("failed to register blacksharkd on the session bus"),
    }
}

async fn stop_actor(actor: JoinHandle<()>) -> Result<()> {
    tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        while !actor.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("timed out waiting for the HID actor to stop")?;
    actor.join().map_err(|_| anyhow!("HID actor panicked"))
}

async fn persist_settings(
    mut config_rx: watch::Receiver<Config>,
    refresh_tx: mpsc::Sender<HidCommand>,
    stopping: Arc<AtomicBool>,
    mut finish: oneshot::Receiver<()>,
    save: impl Fn(&Config) -> Result<()>,
) -> Result<()> {
    let mut dirty = false;
    'save: loop {
        tokio::select! {
            _ = &mut finish => break,
            result = config_rx.changed() => {
                if result.is_err() { break; }
            }
        }
        dirty = true;
        loop {
            tokio::select! {
                _ = &mut finish => break 'save,
                result = config_rx.changed() => {
                    if result.is_err() { break 'save; }
                }
                _ = tokio::time::sleep(DEBOUNCE_INTERVAL) => break,
            }
        }
        let config = config_rx.borrow_and_update().clone();
        match save(&config) {
            Ok(()) => {
                dirty = false;
                info!("config saved");
            }
            Err(error) => warn!("failed to save config: {error:#}"),
        }
        if !stopping.load(Ordering::Acquire) {
            tokio::select! {
                _ = &mut finish => break,
                _ = refresh_tx.send(HidCommand::RefreshSettings) => {}
            }
        }
    }

    let config = {
        let latest = config_rx.borrow();
        if !dirty && !latest.has_changed() {
            return Ok(());
        }
        latest.clone()
    };
    save(&config).context("failed to flush config during shutdown")?;
    info!("config saved");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::ErrorKind;
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn private_bus_rejects_replacement_and_reports_closure() -> Result<()> {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut bus = match child {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                eprintln!("skipping private bus test because dbus-daemon is unavailable");
                return Ok(());
            }
            child => child?,
        };
        let address = timeout(
            Duration::from_secs(3),
            BufReader::new(bus.stdout.take().unwrap())
                .lines()
                .next_line(),
        )
        .await??
        .context("private bus did not print its address")?;

        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (_state_tx, state_rx) = watch::channel(SharedState::default());
        let stopping = Arc::new(AtomicBool::new(false));
        let interface =
            || dbus::HeadsetInterface::new(cmd_tx.clone(), state_rx.clone(), stopping.clone());
        let first =
            register_dbus(connection::Builder::address(address.as_str()), interface()).await?;
        let duplicate =
            register_dbus(connection::Builder::address(address.as_str()), interface()).await;
        assert!(duplicate
            .unwrap_err()
            .to_string()
            .contains("already running"));

        // A caller using zbus's replacement-enabled defaults still cannot take the name.
        let replacement = connection::Builder::address(address.as_str())
            .name(DBUS_NAME)
            .build()
            .await;
        assert!(matches!(replacement, Err(zbus::Error::NameTaken)));

        bus.kill().await?;
        timeout(Duration::from_secs(3), first.closed()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_persists_unseen_acknowledgements_after_the_actor_exits() -> Result<()> {
        let (config_tx, config_rx) = watch::channel(Config::default());
        let (refresh, mut refresh_rx) = mpsc::channel(1);
        let (finish, finish_rx) = oneshot::channel();
        let stopping = Arc::new(AtomicBool::new(true));
        let saves = RefCell::new(Vec::new());

        config_tx.send_modify(|config| config.sidetone = 5);
        config_tx.send_modify(|config| config.sidetone = 8);
        drop(config_tx);
        finish.send(()).unwrap();

        persist_settings(config_rx, refresh, stopping, finish_rx, |config| {
            saves.borrow_mut().push(config.sidetone);
            Ok(())
        })
        .await?;
        assert_eq!(saves.into_inner(), [8]);
        assert!(refresh_rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_without_any_acknowledgements_does_not_create_a_config() -> Result<()> {
        let (config_tx, config_rx) = watch::channel(Config::default());
        let (refresh, _refresh_rx) = mpsc::channel(1);
        let (finish, finish_rx) = oneshot::channel();
        let stopping = Arc::new(AtomicBool::new(true));
        drop(config_tx);
        finish.send(()).unwrap();

        persist_settings(config_rx, refresh, stopping, finish_rx, |_| {
            panic!("a clean configuration must not be written");
        })
        .await
    }
}
