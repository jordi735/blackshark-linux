use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use blackshark_device::{self as device, Device, DeviceError, LinkEvent};
use blackshark_protocol::{cmd, Report};

use crate::config::Config;
use crate::state::SharedState;

// ---------------------------------------------------------------------------
// Public command API
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct BatteryState {
    pub percentage: u8,
    pub charging: bool,
}

pub enum HidCommand {
    SetSidetone {
        level: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    GetBattery {
        reply: oneshot::Sender<Result<BatteryState>>,
    },
    SetAnc {
        enabled: bool,
        level: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    SetPowerSavings {
        minutes: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    SetEq {
        preset: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Reads settings back after a batch of acknowledged changes.
    RefreshSettings,
    /// Periodic wakeup sent by a tokio timer — drives reconnect + battery poll.
    Tick,
    /// Wake the actor so it can observe shutdown while idle.
    Shutdown,
}

// ---------------------------------------------------------------------------
// Actor entry point
// ---------------------------------------------------------------------------

const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Spawn the HID actor on a dedicated OS thread. The handle is opened and used here.
pub fn spawn(
    mut rx: mpsc::Receiver<HidCommand>,
    state_tx: watch::Sender<SharedState>,
    config_tx: watch::Sender<Config>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("hid-actor".into())
        .spawn(move || {
            let mut worker = Worker::new(state_tx, config_tx, stop);
            while let Some(command) = rx.blocking_recv() {
                if worker.stopping() || matches!(command, HidCommand::Shutdown) {
                    break;
                }
                worker.handle(command);
            }
        })
        .expect("failed to spawn hid-actor thread")
}

trait Transport {
    fn send(&self, report: &Report) -> Result<Report, DeviceError>;
    fn drain_inputs(&self) -> Result<(), DeviceError>;
    fn take_link_events(&self) -> Vec<LinkEvent>;
}

impl Transport for Device {
    fn send(&self, report: &Report) -> Result<Report, DeviceError> {
        device::send(self, report)
    }

    fn drain_inputs(&self) -> Result<(), DeviceError> {
        self.drain_inputs()
    }

    fn take_link_events(&self) -> Vec<LinkEvent> {
        self.take_link_events()
    }
}

type SendReport<'a> = dyn FnMut(&Report) -> Result<Report> + 'a;

#[derive(Debug)]
struct LinkLost;

impl std::fmt::Display for LinkLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("headset wireless link unavailable")
    }
}

impl std::error::Error for LinkLost {}

struct Worker<D> {
    device: Option<D>,
    open_err_logged: bool,
    next_battery_poll: Instant,
    poll_soon: bool,
    silent_probes: u8,
    silent_responses: u64,
    rf_wait_count: u32,
    // Invalidate a sequence of HID calls when a link-down arrives between reports.
    link_epoch: u64,
    eq_selected: bool,
    state: watch::Sender<SharedState>,
    config: watch::Sender<Config>,
    stop: Arc<AtomicBool>,
}

impl<D: Transport> Worker<D> {
    fn new(
        state: watch::Sender<SharedState>,
        config: watch::Sender<Config>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            device: None,
            open_err_logged: false,
            next_battery_poll: Instant::now(),
            poll_soon: false,
            silent_probes: 0,
            silent_responses: 0,
            rf_wait_count: 0,
            link_epoch: 0,
            eq_selected: false,
            state,
            config,
            stop,
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn connected(&self) -> bool {
        self.state.borrow().connected
    }

    fn disconnect(&mut self) {
        self.link_epoch += 1;
        self.silent_probes = 0;
        self.poll_soon = true;
        self.state
            .send_if_modified(|state| std::mem::replace(&mut state.connected, false));
    }

    fn consume_link_events(&mut self) {
        let Some(device) = &self.device else { return };
        for event in device.take_link_events() {
            match event {
                LinkEvent::Down => {
                    if self.connected() {
                        info!("headset disconnected: wireless link down");
                    }
                    self.disconnect();
                }
                LinkEvent::Up if !self.connected() => self.poll_soon = true,
                LinkEvent::Up => {}
            }
        }
    }

    fn exchange_result<T>(&mut self, result: Result<T, DeviceError>) -> Result<T> {
        self.consume_link_events();
        match &result {
            Err(error @ (DeviceError::Io { .. } | DeviceError::ShortWrite { .. })) => {
                warn!(?error, "dongle I/O error, closing handle: {error}");
                self.device = None;
                self.rf_wait_count = 0;
                self.disconnect();
            }
            Err(DeviceError::NoResponse) => {
                self.poll_soon = true;
                self.silent_responses += 1;
            }
            _ => {}
        }
        Ok(result?)
    }

    fn ensure_current(&self, epoch: u64) -> Result<()> {
        anyhow::ensure!(!self.stopping(), "daemon is shutting down");
        anyhow::ensure!(epoch == self.link_epoch, LinkLost);
        Ok(())
    }

    fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut SendReport<'_>) -> Result<T>,
    ) -> Result<T> {
        let epoch = self.link_epoch;
        operation(&mut |report| {
            self.ensure_current(epoch)?;
            let device = self
                .device
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("headset not connected"))?;
            let result = device.send(report);
            self.exchange_result(result)
        })
    }

    fn tick(&mut self, open: impl FnOnce() -> Result<D>) {
        if self.device.is_none() {
            match open() {
                Ok(device) => {
                    self.device = Some(device);
                    self.open_err_logged = false;
                    info!("dongle opened, waiting for wireless link");
                }
                Err(error) => {
                    if !self.open_err_logged {
                        warn!("cannot open dongle: {error:#}");
                        self.open_err_logged = true;
                    }
                    return;
                }
            }
        }
        let inputs = self.device.as_ref().unwrap().drain_inputs();
        if self.exchange_result(inputs).is_err() {
            return;
        }
        if self.poll_soon || !self.connected() || Instant::now() >= self.next_battery_poll {
            self.poll_battery();
        }
    }

    fn read_battery(&mut self) -> Result<BatteryState> {
        let epoch = self.link_epoch;
        match self.transaction(query_battery) {
            Ok(_) if epoch != self.link_epoch => Err(LinkLost.into()),
            Ok(battery) => {
                self.silent_probes = 0;
                Ok(battery)
            }
            Err(error) if error.is::<LinkLost>() => {
                if self.connected() {
                    info!("headset disconnected: {error:#}");
                }
                self.disconnect();
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn poll_battery(&mut self) {
        self.poll_soon = false;
        let epoch = self.link_epoch;
        let sample = self.read_battery();
        match sample {
            Ok(battery) => {
                self.rf_wait_count = 0;
                self.next_battery_poll = Instant::now() + BATTERY_POLL_INTERVAL;
                debug!(
                    percentage = battery.percentage,
                    charging = battery.charging,
                    "battery poll"
                );
                if self.connected() {
                    self.publish_battery(&battery);
                } else if let Err(error) = self.restore(epoch, &battery) {
                    debug!("interrupted headset restore: {error:#}");
                }
            }
            Err(error) => self.battery_failure(&error, epoch),
        }
    }

    fn battery_failure(&mut self, error: &anyhow::Error, epoch: u64) {
        if self.device.is_none() || self.stopping() {
            return;
        }
        self.poll_soon = true;
        let silent = matches!(
            error.downcast_ref::<DeviceError>(),
            Some(DeviceError::NoResponse)
        );
        if silent && epoch == self.link_epoch {
            self.silent_probes = self.silent_probes.saturating_add(1);
            if self.connected() && self.silent_probes >= 2 {
                info!("headset disconnected: two battery probes received no response");
                self.disconnect();
            }
        } else {
            self.silent_probes = 0;
        }

        if !self.connected() && (silent || error.is::<LinkLost>()) {
            self.rf_wait_count = self.rf_wait_count.wrapping_add(1);
            if self.rf_wait_count == 1 || self.rf_wait_count.is_multiple_of(12) {
                let attempt = self.rf_wait_count;
                info!(attempt, "waiting for headset: {error:#}");
                self.transaction(|send| {
                    log_dongle_probe(send, attempt);
                    Ok(())
                })
                .ok();
            }
        } else {
            debug!("battery poll failed: {error:#}");
        }
    }

    fn publish_battery(&self, battery: &BatteryState) {
        self.state.send_modify(|s| {
            s.battery_pct = battery.percentage;
            s.charging = battery.charging;
        });
    }

    // A rejected or unsupported operation need not block the rest of the restore.
    // Transport loss or a new RF down edge invalidates the whole sequence.
    fn restore_step<T>(
        &mut self,
        epoch: u64,
        label: &str,
        operation: impl FnOnce(&mut SendReport<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.ensure_current(epoch)?;
        let result = self.transaction(operation);
        self.ensure_current(epoch)?;
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                warn!("{label} failed: {error:#}");
                Ok(None)
            }
        }
    }

    fn restore(&mut self, epoch: u64, battery: &BatteryState) -> Result<()> {
        let silence_before = self.silent_responses;
        let firmware = self.restore_step(epoch, "firmware version read", query_firmware)?;
        let config = self.config.borrow().clone();
        info!(
            sidetone = config.sidetone,
            anc = config.anc_enabled,
            power_savings = config.power_savings_minutes,
            "restoring config to device"
        );
        self.restore_step(epoch, "restore sidetone", |send| {
            set_sidetone(send, config.sidetone)
        })?;
        if self.eq_selected || config.eq_preset != 0 {
            let eq = self.restore_step(epoch, "restore eq", |send| {
                set_eq_preset(send, config.eq_preset)
            })?;
            if eq.is_some() {
                self.state.send_modify(|s| s.eq_preset = config.eq_preset);
            }
        }
        self.restore_step(epoch, "restore anc", |send| {
            set_anc(send, config.anc_enabled, config.anc_level)
        })?;
        self.restore_step(epoch, "restore power_savings", |send| {
            set_power_savings(send, config.power_savings_minutes)
        })?;
        self.sync_from_device(epoch, &config)?;
        // A silent optional command can be unsupported, or the link can have
        // gone away since the first valid battery reply.
        let confirmed;
        let battery = if self.silent_responses != silence_before {
            confirmed = self.read_battery()?;
            self.poll_soon = false;
            &confirmed
        } else {
            battery
        };
        self.state.send_modify(|s| {
            s.connected = true;
            s.connection_generation += 1;
            s.battery_pct = battery.percentage;
            s.charging = battery.charging;
            if let Some(firmware) = firmware {
                s.firmware_version = firmware;
            }
            info!(
                percentage = battery.percentage,
                firmware = s.firmware_version,
                "headset connected"
            );
        });
        Ok(())
    }

    fn sync_from_device(&mut self, epoch: u64, expected: &Config) -> Result<()> {
        let sidetone = self.restore_step(epoch, "sidetone read", query_sidetone)?;
        let anc = self.restore_step(epoch, "anc read", query_anc)?;
        let power_off = self.restore_step(epoch, "auto power-off read", query_power_savings)?;
        debug!(?sidetone, ?anc, ?power_off, "read back device state");

        if sidetone.is_some_and(|v| v != expected.sidetone) {
            warn!(device = ?sidetone, config = expected.sidetone, "sidetone on device differs from config");
        }
        if anc.is_some_and(|(on, lvl)| {
            on != expected.anc_enabled || (on && lvl != expected.anc_level)
        }) {
            warn!(device = ?anc, config_enabled = expected.anc_enabled, config_level = expected.anc_level,
                "ANC on device differs from config");
        }
        if power_off.is_some_and(|v| v != expected.power_savings_minutes) {
            warn!(device = ?power_off, config = expected.power_savings_minutes,
                "auto power-off on device differs from config");
        }
        self.state.send_modify(|s| {
            if let Some(value) = sidetone {
                s.sidetone = value;
            }
            if let Some((enabled, level)) = anc {
                s.anc_enabled = enabled;
                s.anc_level = level;
            }
            if let Some(minutes) = power_off {
                s.power_savings_minutes = minutes;
            }
        });
        Ok(())
    }

    fn setter(
        &mut self,
        name: &str,
        operation: impl FnOnce(&mut SendReport<'_>) -> Result<()>,
        reply: oneshot::Sender<Result<()>>,
        update_state: impl FnOnce(&mut SharedState),
        update_config: impl FnOnce(&mut Config),
    ) -> bool {
        let result = self.transaction(operation);
        let success = result.is_ok();
        match &result {
            Ok(()) => {
                self.state.send_modify(update_state);
                info!("{name} ok");
            }
            Err(error) => warn!("{name} failed: {error:#}"),
        }
        complete_setter(result, &self.config, reply, update_config);
        success
    }
}

impl Worker<Device> {
    fn handle(&mut self, command: HidCommand) {
        match command {
            HidCommand::Tick => self.tick(device::open),
            HidCommand::SetSidetone { level, reply } => {
                self.setter(
                    "set_sidetone",
                    |send| set_sidetone(send, level),
                    reply,
                    |s| s.sidetone = level,
                    |c| c.sidetone = level,
                );
            }
            HidCommand::SetAnc {
                enabled,
                level,
                reply,
            } => {
                self.setter(
                    "set_anc",
                    |send| set_anc(send, enabled, level),
                    reply,
                    |s| {
                        s.anc_enabled = enabled;
                        s.anc_level = level;
                    },
                    |c| {
                        c.anc_enabled = enabled;
                        c.anc_level = level;
                    },
                );
            }
            HidCommand::SetPowerSavings { minutes, reply } => {
                self.setter(
                    "set_power_savings",
                    |send| set_power_savings(send, minutes),
                    reply,
                    |s| s.power_savings_minutes = minutes,
                    |c| c.power_savings_minutes = minutes,
                );
            }
            HidCommand::SetEq { preset, reply } => {
                self.eq_selected |= self.setter(
                    "set_eq",
                    |send| set_eq_preset(send, preset),
                    reply,
                    |s| s.eq_preset = preset,
                    |c| c.eq_preset = preset,
                );
            }
            HidCommand::GetBattery { reply } => {
                let result = self.read_battery();
                if let Ok(battery) = &result {
                    self.publish_battery(battery);
                }
                let _ = reply.send(result);
            }
            HidCommand::RefreshSettings => {
                if self.connected() {
                    let config = self.config.borrow().clone();
                    let _ = self.sync_from_device(self.link_epoch, &config);
                }
            }
            HidCommand::Shutdown => {}
        }
    }
}

fn complete_setter(
    result: Result<()>,
    config_tx: &watch::Sender<Config>,
    reply: oneshot::Sender<Result<()>>,
    update: impl FnOnce(&mut Config),
) {
    // This runs on the HID thread so caller scheduling cannot reorder accepted settings.
    if result.is_ok() {
        config_tx.send_modify(update);
    }
    let _ = reply.send(result);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Ask the dongle whether it can respond independently of the headset.
fn log_dongle_probe(send: &mut SendReport<'_>, attempt: u32) {
    let report = Report::new_with_flags(
        0x60,
        cmd::FLAGS_DONGLE,
        cmd::EDITION_CLASS,
        cmd::EDITION_ID,
        &[0x00, 0x00],
    );
    match send(&report) {
        Ok(report) => info!(attempt, edition = report.args().first().copied().unwrap_or(0),
            "dongle responds, headset does not (headset off, out of range, or not paired to this dongle)"),
        Err(error) if matches!(error.downcast_ref::<DeviceError>(), Some(DeviceError::NoResponse)) => warn!(attempt,
            "dongle itself is not responding; unplug the dongle for ~10s and plug it back in \
             (a reboot is not enough, USB power stays on)"),
        Err(error) => warn!(attempt, "dongle probe failed: {error:#}"),
    }
}

// ---------------------------------------------------------------------------
// HID operations
// ---------------------------------------------------------------------------

fn set_sidetone(send: &mut SendReport<'_>, level: u8) -> Result<()> {
    // "Set Sidetone status" = on; Synapse sends this before setting the volume.
    let enable = Report::new(
        0x60,
        cmd::SIDETONE_ENABLE_CLASS,
        cmd::SIDETONE_ID,
        &[0x01, 0x00],
    );
    send(&enable)?;
    let set = Report::new(
        0x60,
        cmd::SIDETONE_SET_CLASS,
        cmd::SIDETONE_ID,
        &[level, 0x00],
    );
    send(&set)?;
    Ok(())
}

fn query_battery(send: &mut SendReport<'_>) -> Result<BatteryState> {
    let report = Report::new(0x60, cmd::BATTERY_CLASS, cmd::BATTERY_ID, &[0x00]);
    let response = send(&report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "battery response too short");
    // 0xff is the dongle's "no headset linked" sentinel (headset off or out of range).
    if args[0] == 0xff {
        return Err(
            anyhow::Error::new(LinkLost).context("dongle reports no headset linked (battery=0xff)")
        );
    }
    anyhow::ensure!(
        args[0] <= 100,
        "battery percentage out of range: {}",
        args[0]
    );
    Ok(BatteryState {
        percentage: args[0],
        charging: args[1] != 0x00,
    })
}

fn set_anc(send: &mut SendReport<'_>, enabled: bool, level: u8) -> Result<()> {
    let level = level.clamp(cmd::ANC_LEVEL_MIN, cmd::ANC_LEVEL_MAX);
    let report = Report::new(
        0x60,
        cmd::ANC_CLASS,
        cmd::ANC_ID,
        &[enabled as u8, level, 0x00],
    );
    send(&report)?;
    Ok(())
}

fn set_power_savings(send: &mut SendReport<'_>, minutes: u8) -> Result<()> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[minutes, 0x00],
    );
    send(&report)?;
    Ok(())
}

/// Band data per preset (confirmed from Synapse pcap captures).
/// Format: [preset_idx, b0..b8, extra, padding] — 12 bytes total.
/// Band values use sign-magnitude encoding: 0x00=0dB, 0x01=+1dB, 0x81=−1dB.
/// Bands: 60Hz, 170Hz, 310Hz, 600Hz, 1kHz, 3kHz, 6kHz, 12kHz, 16kHz.
const EQ_BANDS: [[u8; 12]; 5] = [
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ], // 0: Flat
    [
        0x01, 0x02, 0x02, 0x05, 0x05, 0x01, 0x81, 0x02, 0x03, 0x03, 0x03, 0x00,
    ], // 1
    [
        0x02, 0x03, 0x03, 0x03, 0x81, 0x84, 0x84, 0x02, 0x03, 0x03, 0x03, 0x00,
    ], // 2
    [
        0x03, 0x02, 0x02, 0x00, 0x00, 0x01, 0x81, 0x81, 0x03, 0x03, 0x03, 0x00,
    ], // 3
    [
        0x04, 0x01, 0x01, 0x81, 0x00, 0x02, 0x00, 0x04, 0x04, 0x04, 0x83, 0x00,
    ], // 4
];

/// Meta args per preset (7 bytes, from captures).
const EQ_META: [[u8; 7]; 5] = [
    [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
    [0x01, 0x01, 0x01, 0x00, 0x01, 0x00, 0x00],
    [0x02, 0x03, 0x01, 0x00, 0x03, 0x00, 0x00],
    [0x03, 0x02, 0x01, 0x00, 0x02, 0x00, 0x00],
    [0x04, 0x04, 0x01, 0x00, 0x0b, 0x00, 0x00],
];

/// Commit args per preset (12 bytes, from captures).
const EQ_COMMIT: [[u8; 12]; 5] = [
    [
        0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x02, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x03, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x04, 0x00, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

fn set_eq_preset(send: &mut SendReport<'_>, preset: u8) -> Result<()> {
    anyhow::ensure!(
        preset < cmd::EQ_PRESET_COUNT,
        "preset index out of range (0–8)"
    );

    // Only presets 0–4 have captured data; 5–8 use flat band data with their index.
    let idx = preset as usize;
    let (bands, meta, commit) = if idx < EQ_BANDS.len() {
        (EQ_BANDS[idx], EQ_META[idx], EQ_COMMIT[idx])
    } else {
        let mut b = EQ_BANDS[0];
        b[0] = preset;
        let mut m = EQ_META[0];
        m[0] = preset;
        let mut c = EQ_COMMIT[0];
        c[0] = preset;
        (b, m, c)
    };

    // 1. GET current state
    send(&Report::new(
        0x60,
        cmd::EQ_STATE_CLASS,
        cmd::EQ_STATE_ID,
        &[0x01, 0x00],
    ))?;

    // 2. SET bands
    send(&Report::new(
        0x60,
        cmd::EQ_BANDS_CLASS,
        cmd::EQ_BANDS_ID,
        &bands,
    ))?;

    // 3. SET meta
    send(&Report::new(
        0x60,
        cmd::EQ_META_CLASS,
        cmd::EQ_META_ID,
        &meta,
    ))?;

    // 4. APPLY
    send(&Report::new(
        0x60,
        cmd::EQ_STATE_CLASS,
        cmd::EQ_STATE_ID,
        &[0x02, 0x00],
    ))?;

    // 5. COMMIT
    send(&Report::new(
        0x60,
        cmd::EQ_COMMIT_CLASS,
        cmd::EQ_COMMIT_ID,
        &commit,
    ))?;

    Ok(())
}

fn query_anc(send: &mut SendReport<'_>) -> Result<(bool, u8)> {
    let report = Report::new(0x60, cmd::ANC_GET_CLASS, cmd::ANC_ID, &[0x00, 0x00, 0x00]);
    let response = send(&report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "anc response too short");
    anyhow::ensure!(args[0] <= 1, "anc enabled flag out of range: {}", args[0]);
    anyhow::ensure!(
        (cmd::ANC_LEVEL_MIN..=cmd::ANC_LEVEL_MAX).contains(&args[1]),
        "anc level out of range: {}",
        args[1]
    );
    Ok((args[0] == 1, args[1]))
}

fn query_power_savings(send: &mut SendReport<'_>) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_GET_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[0x00, 0x00],
    );
    let response = send(&report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "auto power-off response empty");
    Ok(args[0])
}

/// Firmware as "1.4.4", or "1.4.4 / 1.3.3" when the two reported components differ.
fn query_firmware(send: &mut SendReport<'_>) -> Result<String> {
    let report = Report::new(0x60, cmd::FIRMWARE_CLASS, cmd::FIRMWARE_ID, &[0x00; 9]);
    let response = send(&report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 8, "firmware response too short");
    let fmt = |v: &[u8]| {
        if v[3] == 0 {
            format!("{}.{}.{}", v[0], v[1], v[2])
        } else {
            format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
        }
    };
    let (a, b) = (fmt(&args[0..4]), fmt(&args[4..8]));
    Ok(if a == b { a } else { format!("{a} / {b}") })
}

fn query_sidetone(send: &mut SendReport<'_>) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::SIDETONE_GET_CLASS,
        cmd::SIDETONE_ID,
        &[0x00, 0x00],
    );
    let response = send(&report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "sidetone response empty");
    anyhow::ensure!(
        args[0] <= cmd::SIDETONE_MAX,
        "sidetone out of range: {}",
        args[0]
    );
    Ok(args[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};

    type Reply = (u8, Result<Vec<u8>, DeviceError>);

    #[derive(Default)]
    struct ScriptedDevice {
        replies: RefCell<VecDeque<Reply>>,
        idle: RefCell<Option<Result<Vec<LinkEvent>, DeviceError>>>,
        events: RefCell<Vec<LinkEvent>>,
        requests: RefCell<Vec<Report>>,
    }

    impl ScriptedDevice {
        fn queue(&self, class: u8, reply: Result<Vec<u8>, DeviceError>) {
            self.replies.borrow_mut().push_back((class, reply));
        }

        fn queue_restore(&self, battery: u8, sidetone: u8) {
            self.queue(cmd::BATTERY_CLASS, Ok(vec![battery, 0]));
            self.queue(cmd::FIRMWARE_CLASS, Ok(vec![1, 4, 4, 0, 1, 4, 4, 0]));
            self.queue(cmd::SIDETONE_ENABLE_CLASS, Ok(vec![]));
            self.queue(cmd::SIDETONE_SET_CLASS, Ok(vec![]));
            self.queue(cmd::ANC_CLASS, Ok(vec![]));
            self.queue(cmd::POWER_SAVINGS_CLASS, Ok(vec![]));
            self.queue(cmd::SIDETONE_GET_CLASS, Ok(vec![sidetone]));
            self.queue(cmd::ANC_GET_CLASS, Ok(vec![0, 1]));
            self.queue(cmd::POWER_SAVINGS_GET_CLASS, Ok(vec![0]));
        }

        fn pending(&self) -> bool {
            !self.replies.borrow().is_empty()
        }
    }

    impl Transport for ScriptedDevice {
        fn send(&self, report: &Report) -> Result<Report, DeviceError> {
            self.requests.borrow_mut().push(*report);
            let (class, reply) = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected HID request");
            assert_eq!(report.as_bytes()[10], class);
            Ok(Report::new(0x60, class, 1, &reply?))
        }

        fn drain_inputs(&self) -> Result<(), DeviceError> {
            if let Some(idle) = self.idle.take() {
                self.events.borrow_mut().extend(idle?);
            }
            Ok(())
        }

        fn take_link_events(&self) -> Vec<LinkEvent> {
            self.events.take()
        }
    }

    fn new_worker() -> Worker<ScriptedDevice> {
        let (state, _) = watch::channel(SharedState::default());
        let (config, _) = watch::channel(Config::default());
        Worker::new(state, config, Arc::new(AtomicBool::new(false)))
    }

    fn connected_worker() -> Worker<ScriptedDevice> {
        let mut worker = new_worker();
        worker.tick(|| {
            let device = ScriptedDevice::default();
            device.queue_restore(82, 0);
            Ok(device)
        });
        assert!(worker.connected());
        assert!(!worker.device.as_ref().unwrap().pending());
        worker
    }

    #[test]
    fn idle_down_and_duplicate_up_restore_latest_settings_once() {
        let mut worker = connected_worker();
        let disk_config = worker.config.subscribe();
        let device = worker.device.as_ref().unwrap();
        device.queue(cmd::SIDETONE_ENABLE_CLASS, Ok(vec![]));
        device.queue(cmd::SIDETONE_SET_CLASS, Ok(vec![]));
        let (reply, result) = oneshot::channel();
        assert!(worker.setter(
            "test sidetone",
            |send| set_sidetone(send, 7),
            reply,
            |state| state.sidetone = 7,
            |config| config.sidetone = 7
        ));
        result.blocking_recv().unwrap().unwrap();
        assert!(disk_config.has_changed().unwrap());

        let device = worker.device.as_ref().unwrap();
        *device.idle.borrow_mut() = Some(Ok(vec![LinkEvent::Down, LinkEvent::Up, LinkEvent::Up]));
        device.queue_restore(82, 7);
        worker.tick(|| panic!("RF reconnect must keep the USB handle"));
        let device = worker.device.as_ref().unwrap();
        assert!(!device.pending());
        assert_eq!(worker.state.borrow().connection_generation, 2);
        let requests = device.requests.borrow();
        let restored = requests
            .iter()
            .rev()
            .find(|r| r.as_bytes()[10] == cmd::SIDETONE_SET_CLASS)
            .unwrap();
        assert_eq!(restored.args(), &[7, 0]);
        drop(requests);

        *device.idle.borrow_mut() = Some(Ok(vec![LinkEvent::Up]));
        worker.tick(|| panic!("no reconnect expected"));
        assert_eq!(worker.state.borrow().connection_generation, 2);
    }

    #[test]
    fn idle_transport_failure_drops_the_handle_and_reopens_on_next_tick() {
        let mut worker = connected_worker();
        *worker.device.as_ref().unwrap().idle.borrow_mut() = Some(Err(DeviceError::ShortWrite {
            expected: 64,
            actual: 63,
        }));
        worker.tick(|| panic!("reopen only on the next tick"));
        assert!(worker.device.is_none());
        assert!(!worker.connected());
        worker.tick(|| {
            let new_device = ScriptedDevice::default();
            new_device.queue_restore(81, 0);
            Ok(new_device)
        });
        assert!(worker.connected());
        assert_eq!(worker.state.borrow().battery_pct, 81);
    }

    #[test]
    fn readback_transport_loss_aborts_restore_before_publishing_ready() {
        let mut worker = new_worker();
        worker.tick(|| {
            let device = ScriptedDevice::default();
            device.queue_restore(82, 0);
            device.replies.borrow_mut().truncate(6);
            device.queue(
                cmd::SIDETONE_GET_CLASS,
                Err(DeviceError::ShortWrite {
                    expected: 64,
                    actual: 63,
                }),
            );
            Ok(device)
        });
        assert!(!worker.connected());
        assert!(worker.device.is_none());
        assert_eq!(worker.state.borrow().connection_generation, 0);
    }

    #[test]
    fn restore_with_silence_requires_another_valid_battery_sample() {
        for reachable in [false, true] {
            let mut worker = new_worker();
            worker.tick(|| {
                let device = ScriptedDevice::default();
                device.queue_restore(82, 0);
                device.replies.borrow_mut()[1].1 = Err(DeviceError::NoResponse);
                let confirmation = if reachable {
                    Ok(vec![82, 1])
                } else {
                    Err(DeviceError::NoResponse)
                };
                device.queue(cmd::BATTERY_CLASS, confirmation);
                Ok(device)
            });
            assert!(!worker.device.as_ref().unwrap().pending());
            assert_eq!(worker.connected(), reachable);
            assert_eq!(worker.state.borrow().charging, reachable);
        }
    }

    #[test]
    fn setter_silence_and_inconclusive_polls_do_not_cause_a_restore() {
        let mut worker = connected_worker();
        let device = worker.device.as_ref().unwrap();
        device.queue(cmd::POWER_SAVINGS_CLASS, Err(DeviceError::NoResponse));
        let (reply, result) = oneshot::channel();
        assert!(!worker.setter(
            "test timer",
            |send| set_power_savings(send, 15),
            reply,
            |state| state.power_savings_minutes = 15,
            |config| config.power_savings_minutes = 15
        ));
        assert!(result.blocking_recv().unwrap().is_err());
        assert_eq!(worker.config.borrow().power_savings_minutes, 0);
        assert!(worker.connected());

        for error in [
            DeviceError::NoResponse,
            DeviceError::Busy,
            DeviceError::NoResponse,
        ] {
            worker
                .device
                .as_ref()
                .unwrap()
                .queue(cmd::BATTERY_CLASS, Err(error));
            worker.tick(|| panic!("keep the USB handle"));
            assert!(worker.connected());
        }
        let device = worker.device.as_ref().unwrap();
        device.queue(cmd::BATTERY_CLASS, Ok(vec![82, 1]));
        worker.tick(|| panic!("keep the USB handle"));
        assert!(worker.state.borrow().charging);
        assert_eq!(worker.state.borrow().connection_generation, 1);
    }

    #[test]
    fn polling_fallback_disconnects_after_two_silent_battery_probes() {
        let mut worker = connected_worker();
        worker.poll_soon = true;
        worker
            .device
            .as_ref()
            .unwrap()
            .queue(cmd::BATTERY_CLASS, Err(DeviceError::NoResponse));
        worker.tick(|| panic!("keep the USB handle"));
        assert!(worker.connected());

        let device = worker.device.as_ref().unwrap();
        device.queue(cmd::BATTERY_CLASS, Err(DeviceError::NoResponse));
        device.queue(cmd::EDITION_CLASS, Ok(vec![1]));
        worker.tick(|| panic!("keep the USB handle"));
        assert!(!worker.connected());
        assert!(worker.device.is_some());
    }

    #[test]
    fn explicit_battery_sample_breaks_a_silence_streak_and_rejects_stale_replies() {
        let mut worker = connected_worker();
        worker.silent_probes = 1;
        worker
            .device
            .as_ref()
            .unwrap()
            .queue(cmd::BATTERY_CLASS, Ok(vec![82, 0]));
        assert_eq!(worker.read_battery().unwrap().percentage, 82);
        assert_eq!(worker.silent_probes, 0);

        let device = worker.device.as_ref().unwrap();
        device.events.borrow_mut().push(LinkEvent::Down);
        device.queue(cmd::BATTERY_CLASS, Ok(vec![82, 0]));
        assert!(worker.read_battery().unwrap_err().is::<LinkLost>());
        assert!(!worker.connected());
    }

    #[test]
    fn reconnect_can_read_the_latest_acknowledged_setting_before_the_save() {
        let (config_tx, disk_rx) = watch::channel(Config::default());
        let (first_reply, first_result) = oneshot::channel();
        let (second_reply, second_result) = oneshot::channel();

        complete_setter(Ok(()), &config_tx, first_reply, |c| c.sidetone = 4);
        complete_setter(Ok(()), &config_tx, second_reply, |c| c.sidetone = 7);

        // The disk reader has yet to consume any update. Reconnect reads the sender directly.
        assert!(disk_rx.has_changed().unwrap());
        assert_eq!(config_tx.borrow().sidetone, 7);
        second_result.blocking_recv().unwrap().unwrap();
        first_result.blocking_recv().unwrap().unwrap();
        assert_eq!(config_tx.borrow().sidetone, 7);
    }

    #[test]
    fn failed_setter_keeps_the_acknowledged_setting() {
        let (config_tx, disk_rx) = watch::channel(Config {
            sidetone: 4,
            ..Config::default()
        });
        let (reply, result) = oneshot::channel();

        complete_setter(
            Err(anyhow::anyhow!("write failed")),
            &config_tx,
            reply,
            |c| {
                c.sidetone = 7;
            },
        );

        assert!(result.blocking_recv().unwrap().is_err());
        assert!(!disk_rx.has_changed().unwrap());
        assert_eq!(config_tx.borrow().sidetone, 4);
    }
}
