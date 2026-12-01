use std::sync::{Arc, Mutex};
use std::time::Duration;

use blackshark_client::{headset_proxy_for_owner, observe_headset, HeadsetProxy, HeadsetState};
use slint::ComponentHandle;
use tokio::sync::mpsc;
use zbus::{names::OwnedUniqueName, Connection};

use crate::{pipewire::RoutingRequest, MainWindow};

const SLIDER_DEBOUNCE: Duration = Duration::from_millis(150);
const SERVICE: &str = "blacksharkd.service";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Setting {
    Eq(u8),
    Sidetone(u8),
    Anc(bool, u8),
    PowerSavings(u8),
}

impl Setting {
    fn slot(self) -> usize {
        match self {
            Self::Eq(_) => 0,
            Self::Sidetone(_) => 1,
            Self::Anc(_, _) => 2,
            Self::PowerSavings(_) => 3,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Eq(_) => "EQ preset",
            Self::Sidetone(_) => "sidetone",
            Self::Anc(_, _) => "noise cancellation",
            Self::PowerSavings(_) => "auto-shutoff",
        }
    }

    async fn send(self, proxy: &HeadsetProxy<'_>) -> zbus::Result<()> {
        match self {
            Self::Eq(preset) => proxy.set_eq(preset).await,
            Self::Sidetone(level) => proxy.set_sidetone(level).await,
            Self::Anc(enabled, level) => proxy.set_anc(enabled, level).await,
            Self::PowerSavings(minutes) => proxy.set_power_savings(minutes).await,
        }
    }

    fn save(self, state: &mut HeadsetState) {
        match self {
            Self::Eq(preset) => state.eq_preset = preset,
            Self::Sidetone(level) => state.sidetone = level,
            Self::Anc(enabled, level) => {
                state.anc_enabled = enabled;
                state.anc_level = level;
            }
            Self::PowerSavings(minutes) => state.power_savings_minutes = minutes,
        }
    }

    fn show(self, window: &MainWindow) {
        match self {
            Self::Eq(preset) => window.set_eq_preset(preset.into()),
            Self::Sidetone(level) => window.set_sidetone(level.into()),
            Self::Anc(enabled, level) => {
                window.set_anc_enabled(enabled);
                window.set_anc_level(level.into());
            }
            Self::PowerSavings(minutes) => {
                window.set_power_savings_index((minutes / 15).min(4).into())
            }
        }
    }
}

struct Request {
    owner: OwnedUniqueName,
    epoch: u64,
    revision: u64,
    setting: Setting,
}

#[derive(Default)]
struct Controls {
    confirmed: HeadsetState,
    observed_settings: [Option<Setting>; 4],
    pending: [Option<u64>; 4],
    epoch: u64,
    displayed_epoch: Option<u64>,
    revision: u64,
    clear_error: bool,
}

impl Controls {
    fn observe(&mut self, mut snapshot: HeadsetState) {
        let reset = self.confirmed.owner != snapshot.owner
            || self.confirmed.connected != snapshot.connected;
        if reset {
            self.pending.fill(None);
            self.epoch += 1;
            self.clear_error = true;
        }
        // A battery update can carry old cached values until a setter's property signal arrives.
        let observed = settings(&snapshot).map(Some);
        if !reset {
            for value in settings(&self.confirmed) {
                let slot = value.slot();
                if observed[slot] == self.observed_settings[slot] {
                    value.save(&mut snapshot);
                }
            }
        }
        self.observed_settings = observed;
        self.confirmed = snapshot;
    }

    fn begin(&mut self, setting: Setting) -> Option<Request> {
        if !self.confirmed.connected || self.displayed_epoch != Some(self.epoch) {
            return None;
        }
        let owner = self.confirmed.owner.clone()?;
        self.revision += 1;
        self.pending[setting.slot()] = Some(self.revision);
        Some(Request {
            owner,
            epoch: self.epoch,
            revision: self.revision,
            setting,
        })
    }

    fn is_active_owner(&self, request: &Request) -> bool {
        self.confirmed.connected
            && self.epoch == request.epoch
            && self.confirmed.owner.as_ref() == Some(&request.owner)
    }

    fn is_current(&self, request: &Request) -> bool {
        self.is_active_owner(request)
            && self.pending[request.setting.slot()] == Some(request.revision)
    }

    fn finish(&mut self, request: &Request, acknowledged: bool) -> Option<Setting> {
        if !self.is_active_owner(request) {
            return None;
        }
        // An older request may have already reached the headset before the new input.
        // Remember its acknowledged value without replacing the newer value in the window.
        if acknowledged {
            request.setting.save(&mut self.confirmed);
        }
        if !self.is_current(request) {
            return None;
        }
        let slot = request.setting.slot();
        self.pending[slot] = None;
        Some(settings(&self.confirmed)[slot])
    }
}

fn settings(snapshot: &HeadsetState) -> [Setting; 4] {
    [
        Setting::Eq(snapshot.eq_preset),
        Setting::Sidetone(snapshot.sidetone),
        Setting::Anc(snapshot.anc_enabled, snapshot.anc_level),
        Setting::PowerSavings(snapshot.power_savings_minutes),
    ]
}

#[derive(Clone)]
struct Desktop {
    window: slint::Weak<MainWindow>,
    connection: Connection,
    controls: Arc<Mutex<Controls>>,
    command: Arc<tokio::sync::Mutex<()>>,
}

impl Desktop {
    fn request(&self, setting: Setting) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(request) = self.controls.lock().unwrap().begin(setting) else {
            return;
        };
        window.set_setting_error("".into());

        let desktop = self.clone();
        tokio::spawn(async move {
            if matches!(setting, Setting::Sidetone(_) | Setting::Anc(_, _)) {
                tokio::time::sleep(SLIDER_DEBOUNCE).await;
            }

            // Serialize physical requests, including when a newer slider value supersedes one.
            let command = desktop.command.lock().await;
            if !desktop.controls.lock().unwrap().is_current(&request) {
                return;
            }
            let result = match headset_proxy_for_owner(&desktop.connection, &request.owner).await {
                Ok(proxy) => {
                    if !desktop.controls.lock().unwrap().is_current(&request) {
                        return;
                    }
                    setting.send(&proxy).await
                }
                Err(error) => Err(error),
            };
            let label = setting.label();
            let controls = desktop.controls.clone();
            let window = desktop.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let value = controls.lock().unwrap().finish(&request, result.is_ok());
                if let (Some(value), Some(window)) = (value, window.upgrade()) {
                    value.show(&window);
                    if let Err(error) = result {
                        window.set_setting_error(format!("Could not set {label}. {error}").into());
                    }
                }
            });
            drop(command);
        });
    }

    fn publish(&self, snapshot: HeadsetState) -> Result<(), slint::EventLoopError> {
        let controls = self.controls.clone();
        controls.lock().unwrap().observe(snapshot);
        let window = self.window.clone();
        slint::invoke_from_event_loop(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let (clear_error, connected, reachable, battery, charging, values, pending) = {
                let mut controls = controls.lock().unwrap();
                let connected = controls.confirmed.owner.is_some() && controls.confirmed.connected;
                controls.displayed_epoch = connected.then_some(controls.epoch);
                let clear_error = std::mem::take(&mut controls.clear_error);
                let state = &controls.confirmed;
                let values = if connected {
                    settings(state)
                } else {
                    settings(&HeadsetState::default())
                };
                (
                    clear_error,
                    connected,
                    state.owner.is_some(),
                    if connected {
                        state.battery_percentage
                    } else {
                        0
                    },
                    connected && state.charging,
                    values,
                    controls.pending,
                )
            };
            window.set_daemon_reachable(reachable);
            window.set_connected(connected);
            window.set_battery_pct(battery.into());
            window.set_charging(charging);
            if clear_error {
                window.set_setting_error("".into());
            }
            for (value, pending) in values.into_iter().zip(pending) {
                if pending.is_none() {
                    value.show(&window);
                }
            }
        })
    }
}

pub fn connect(
    window: &MainWindow,
    connection: Connection,
    routing: mpsc::UnboundedSender<RoutingRequest>,
) {
    let desktop = Desktop {
        window: window.as_weak(),
        connection,
        controls: Arc::new(Mutex::new(Controls::default())),
        command: Arc::new(tokio::sync::Mutex::new(())),
    };

    let target = desktop.clone();
    window.on_set_eq(move |preset| target.request(Setting::Eq(preset as u8)));
    let target = desktop.clone();
    window.on_set_sidetone(move |level| target.request(Setting::Sidetone(level as u8)));
    let target = desktop.clone();
    window.on_set_anc(move |enabled, level| target.request(Setting::Anc(enabled, level as u8)));
    let target = desktop.clone();
    window
        .on_set_power_savings(move |minutes| target.request(Setting::PowerSavings(minutes as u8)));

    tokio::spawn(async move {
        let mut observer = match observe_headset(&desktop.connection).await {
            Ok(observer) => observer,
            Err(error) => {
                eprintln!("blackshark-gui: could not watch the headset daemon: {error}");
                return;
            }
        };
        let mut last_connection = None;
        while let Some(update) = observer.next().await {
            match update {
                Ok(snapshot) => {
                    let connection = snapshot
                        .owner
                        .clone()
                        .map(|owner| (owner, snapshot.connected));
                    if connection != last_connection {
                        if let Some((_, connected)) = &connection {
                            let _ = routing.send(RoutingRequest::HeadsetConnection(*connected));
                        }
                        last_connection = connection;
                    }
                    if desktop.publish(snapshot).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    eprintln!("blackshark-gui: could not read headset state: {error}");
                }
            }
        }
        let _ = desktop.publish(HeadsetState::default());
    });
}

async fn installed_daemon_status() -> (String, bool) {
    let Ok(result) = tokio::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            SERVICE,
        ])
        .output()
        .await
    else {
        return ("Unknown".into(), false);
    };
    let stdout = String::from_utf8_lossy(&result.stdout);
    let property = |name| stdout.lines().find_map(|line| line.strip_prefix(name));
    match property("LoadState=") {
        Some("loaded") => (property("ActiveState=").unwrap_or("Unknown").into(), true),
        Some("not-found") => ("Not installed".into(), false),
        Some(state) => (state.into(), false),
        None => ("Unknown".into(), false),
    }
}

async fn update_systemd_view(
    window: slint::Weak<MainWindow>,
    error: Option<String>,
) -> Result<(), slint::EventLoopError> {
    let (status, available) = installed_daemon_status().await;
    slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_daemon_status(status.into());
            window.set_daemon_service_available(available);
            if let Some(error) = error {
                window.set_daemon_service_error(error.into());
            }
        }
    })
}

fn change_installed_service(window: slint::Weak<MainWindow>, action: &'static str) {
    tokio::spawn(async move {
        let result = tokio::process::Command::new("systemctl")
            .args(["--user", action, SERVICE])
            .output()
            .await;
        let error = match result {
            Ok(output) if output.status.success() => String::new(),
            Ok(output) => format!(
                "Could not {action} the installed service. {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => format!("Could not {action} the installed service. {error}"),
        };
        let _ = update_systemd_view(window, Some(error)).await;
    });
}

pub fn connect_systemd(window: &MainWindow) {
    let weak = window.as_weak();
    window.on_start_daemon(move || change_installed_service(weak.clone(), "start"));
    let weak = window.as_weak();
    window.on_stop_daemon(move || change_installed_service(weak.clone(), "stop"));
    let weak = window.as_weak();
    window.on_restart_daemon(move || change_installed_service(weak.clone(), "restart"));

    let weak = window.as_weak();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            if update_systemd_view(weak.clone(), None).await.is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(owner: &str, sidetone: u8) -> HeadsetState {
        HeadsetState {
            owner: Some(OwnedUniqueName::try_from(owner.to_owned()).unwrap()),
            connected: true,
            sidetone,
            ..HeadsetState::default()
        }
    }

    #[test]
    fn current_failure_restores_the_last_acknowledged_value() {
        let mut controls = Controls::default();
        controls.observe(connected(":1.3", 1));
        controls.displayed_epoch = Some(controls.epoch);
        let first = controls.begin(Setting::Sidetone(2)).unwrap();
        let second = controls.begin(Setting::Sidetone(3)).unwrap();

        assert!(controls.finish(&first, true).is_none());
        assert!(matches!(
            controls.finish(&second, false),
            Some(Setting::Sidetone(2))
        ));
    }

    #[test]
    fn unrelated_snapshot_does_not_replace_a_locally_acknowledged_setting() {
        let mut controls = Controls::default();
        let mut observed = connected(":1.3", 1);
        controls.observe(observed.clone());
        controls.displayed_epoch = Some(controls.epoch);
        let first = controls.begin(Setting::Sidetone(2)).unwrap();
        controls.finish(&first, true);

        observed.battery_percentage = 75;
        controls.observe(observed.clone());
        let second = controls.begin(Setting::Sidetone(3)).unwrap();
        assert!(matches!(
            controls.finish(&second, false),
            Some(Setting::Sidetone(2))
        ));

        observed.sidetone = 5;
        controls.observe(observed);
        assert_eq!(controls.confirmed.sidetone, 5);
    }

    #[test]
    fn obsolete_failure_never_changes_the_current_request() {
        let mut controls = Controls::default();
        controls.observe(connected(":1.3", 1));
        controls.displayed_epoch = Some(controls.epoch);
        let earlier = controls.begin(Setting::Sidetone(2)).unwrap();
        let later = controls.begin(Setting::Sidetone(3)).unwrap();

        assert!(controls.finish(&earlier, false).is_none());
        assert!(controls.is_current(&later));
    }

    #[test]
    fn commands_from_the_old_display_cannot_reach_a_replacement_daemon() {
        let mut controls = Controls::default();
        controls.observe(connected(":1.3", 1));
        controls.displayed_epoch = Some(controls.epoch);
        let earlier = controls.begin(Setting::Sidetone(2)).unwrap();
        controls.observe(HeadsetState::default());
        controls.observe(connected(":1.4", 6));

        assert!(controls.begin(Setting::Sidetone(3)).is_none());
        assert!(controls.finish(&earlier, true).is_none());
        assert_eq!(controls.confirmed.sidetone, 6);

        controls.displayed_epoch = Some(controls.epoch);
        let later = controls.begin(Setting::Sidetone(7)).unwrap();
        assert_ne!(earlier.owner, later.owner);
    }
}
