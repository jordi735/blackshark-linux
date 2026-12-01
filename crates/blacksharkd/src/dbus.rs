use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, watch};
use zbus::interface;

use crate::hid_actor::{BatteryState, HidCommand};
use crate::state::SharedState;

pub struct HeadsetInterface {
    cmd_tx: mpsc::Sender<HidCommand>,
    state_rx: watch::Receiver<SharedState>,
    stopping: Arc<AtomicBool>,
}

impl HeadsetInterface {
    pub fn new(
        cmd_tx: mpsc::Sender<HidCommand>,
        state_rx: watch::Receiver<SharedState>,
        stopping: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cmd_tx,
            state_rx,
            stopping,
        }
    }

    async fn send_cmd<T>(
        &self,
        cmd: HidCommand,
        rx: oneshot::Receiver<anyhow::Result<T>>,
    ) -> zbus::fdo::Result<T> {
        let stopping = || self.stopping.load(Ordering::Acquire);
        let stopped = || zbus::fdo::Error::Failed("daemon shutting down".into());
        if stopping() {
            return Err(stopped());
        }
        let permit = self.cmd_tx.reserve().await.map_err(|_| stopped())?;
        if stopping() {
            return Err(stopped());
        }
        permit.send(cmd);
        rx.await
            .map_err(|_| {
                if stopping() {
                    stopped()
                } else {
                    zbus::fdo::Error::Failed("HID actor died".into())
                }
            })?
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
}

#[interface(name = "net.blackshark1.Headset")]
impl HeadsetInterface {
    /// Set sidetone level (0–15).
    async fn set_sidetone(&self, level: u8) -> zbus::fdo::Result<()> {
        if level > 15 {
            return Err(zbus::fdo::Error::InvalidArgs("level must be 0–15".into()));
        }
        let (tx, rx) = oneshot::channel();
        self.send_cmd(HidCommand::SetSidetone { level, reply: tx }, rx)
            .await
    }

    /// Set Active Noise Cancellation. level = 1–4.
    async fn set_anc(&self, enabled: bool, level: u8) -> zbus::fdo::Result<()> {
        if !(1..=4).contains(&level) {
            return Err(zbus::fdo::Error::InvalidArgs("level must be 1–4".into()));
        }
        let (tx, rx) = oneshot::channel();
        self.send_cmd(
            HidCommand::SetAnc {
                enabled,
                level,
                reply: tx,
            },
            rx,
        )
        .await
    }

    /// Set EQ preset (0–8). Preset 0 = flat.
    async fn set_eq(&self, preset: u8) -> zbus::fdo::Result<()> {
        if preset >= 9 {
            return Err(zbus::fdo::Error::InvalidArgs("preset must be 0–8".into()));
        }
        let (tx, rx) = oneshot::channel();
        self.send_cmd(HidCommand::SetEq { preset, reply: tx }, rx)
            .await
    }

    /// Set power savings timeout. minutes = 0 (off), 15, 30, 45, or 60.
    async fn set_power_savings(&self, minutes: u8) -> zbus::fdo::Result<()> {
        if ![0u8, 15, 30, 45, 60].contains(&minutes) {
            return Err(zbus::fdo::Error::InvalidArgs(
                "minutes must be 0, 15, 30, 45, or 60".into(),
            ));
        }
        let (tx, rx) = oneshot::channel();
        self.send_cmd(HidCommand::SetPowerSavings { minutes, reply: tx }, rx)
            .await
    }

    /// Returns (percentage, charging).
    async fn get_battery(&self) -> zbus::fdo::Result<(u8, bool)> {
        let (tx, rx) = oneshot::channel::<anyhow::Result<BatteryState>>();
        let state = self
            .send_cmd(HidCommand::GetBattery { reply: tx }, rx)
            .await?;
        Ok((state.percentage, state.charging))
    }

    /// Whether the headset is currently reachable.
    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.state_rx.borrow().connected
    }

    /// Cached battery percentage (updated every 5 minutes or on explicit GetBattery call).
    #[zbus(property)]
    async fn battery_percentage(&self) -> u8 {
        self.state_rx.borrow().battery_pct
    }

    /// Charging state from the most recent battery sample.
    #[zbus(property)]
    async fn charging(&self) -> bool {
        self.state_rx.borrow().charging
    }

    /// Cached sidetone level (0–15).
    #[zbus(property)]
    async fn sidetone(&self) -> u8 {
        self.state_rx.borrow().sidetone
    }

    #[zbus(property)]
    async fn eq_preset(&self) -> u8 {
        self.state_rx.borrow().eq_preset
    }

    #[zbus(property)]
    async fn anc_enabled(&self) -> bool {
        self.state_rx.borrow().anc_enabled
    }

    #[zbus(property)]
    async fn anc_level(&self) -> u8 {
        self.state_rx.borrow().anc_level
    }

    #[zbus(property)]
    async fn power_savings_minutes(&self) -> u8 {
        self.state_rx.borrow().power_savings_minutes
    }

    /// Firmware version read from the headset ("1.4.4"); empty until connected.
    #[zbus(property)]
    async fn firmware_version(&self) -> String {
        self.state_rx.borrow().firmware_version.clone()
    }

    /// Emitted on connection and when battery percentage or charging changes.
    #[zbus(signal)]
    pub async fn battery_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        percentage: u8,
        charging: bool,
    ) -> zbus::Result<()>;
}
