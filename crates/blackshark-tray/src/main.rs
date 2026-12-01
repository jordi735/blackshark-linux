use std::time::Duration;

use anyhow::Result;
use blackshark_client::{
    headset_proxy_for_owner, observe_headset, HeadsetProxy, HeadsetState, EQ_PRESET_NAMES,
};
use ksni::{self, menu::*, Icon, Tray, TrayMethods};
use tokio::{
    process::Command,
    sync::{mpsc, watch},
};
use zbus::names::OwnedUniqueName;
use zbus::Connection;

#[derive(Clone, Copy)]
enum Setting {
    Sidetone(u8),
    Eq(u8),
    Anc { enabled: bool, level: u8 },
    PowerSavings(u8),
}

impl Setting {
    fn name(self) -> &'static str {
        match self {
            Self::Sidetone(_) => "sidetone",
            Self::Eq(_) => "EQ",
            Self::Anc { .. } => "ANC",
            Self::PowerSavings(_) => "power savings",
        }
    }

    async fn apply(self, proxy: &HeadsetProxy<'_>) -> zbus::Result<()> {
        match self {
            Self::Sidetone(level) => proxy.set_sidetone(level).await,
            Self::Eq(preset) => proxy.set_eq(preset).await,
            Self::Anc { enabled, level } => proxy.set_anc(enabled, level).await,
            Self::PowerSavings(minutes) => proxy.set_power_savings(minutes).await,
        }
    }
}

enum Action {
    Set {
        owner: OwnedUniqueName,
        generation: u64,
        setting: Setting,
        request: u64,
    },
    ManageService {
        verb: &'static str,
        request: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum InstalledService {
    NotInstalled,
    Loaded(String),
    Unusable(String),
    Unavailable,
}

impl InstalledService {
    fn from_properties(properties: &str) -> Self {
        let property = |name| {
            properties
                .lines()
                .filter_map(|line| line.split_once('='))
                .find_map(|(key, value)| (key == name).then_some(value))
        };
        match property("LoadState") {
            Some("not-found") => Self::NotInstalled,
            Some("loaded") => Self::Loaded(property("ActiveState").unwrap_or("unknown").into()),
            Some(state) => Self::Unusable(state.into()),
            None => Self::Unavailable,
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::NotInstalled => "not installed",
            Self::Loaded(state) | Self::Unusable(state) => state,
            Self::Unavailable => "unavailable",
        }
    }

    fn can_manage(&self) -> bool {
        matches!(self, Self::Loaded(_))
    }
}

struct BlacksharkTray {
    headset: HeadsetState,
    installed_service: InstalledService,
    actions: mpsc::UnboundedSender<Action>,
    owner_generation: u64,
    latest_request: u64,
    error: Option<String>,
}

impl BlacksharkTray {
    fn update_headset(&mut self, headset: HeadsetState) -> bool {
        let changed_owner = self.headset.owner != headset.owner;
        if changed_owner {
            self.owner_generation += 1;
            self.error = None;
        }
        self.headset = headset;
        changed_owner
    }

    fn begin_request(&mut self) -> u64 {
        self.latest_request += 1;
        self.error = None;
        self.latest_request
    }

    fn has_owner(&self, owner: &OwnedUniqueName, generation: u64) -> bool {
        self.owner_generation == generation && self.headset.owner.as_ref() == Some(owner)
    }

    fn setting_item(
        &self,
        label: String,
        owner: &OwnedUniqueName,
        setting: Setting,
    ) -> MenuItem<Self> {
        let owner = owner.clone();
        let generation = self.owner_generation;
        MenuItem::Standard(StandardItem {
            label,
            activate: Box::new(move |tray: &mut Self| {
                if tray.headset.connected && tray.has_owner(&owner, generation) {
                    let request = tray.begin_request();
                    let _ = tray.actions.send(Action::Set {
                        owner: owner.clone(),
                        generation,
                        setting,
                        request,
                    });
                }
            }),
            ..Default::default()
        })
    }

    fn finish_setting(
        &mut self,
        owner: &OwnedUniqueName,
        generation: u64,
        request: u64,
        error: Option<String>,
    ) {
        if self.has_owner(owner, generation) && request == self.latest_request {
            self.error = error;
        }
    }
}

impl Tray for BlacksharkTray {
    fn id(&self) -> String {
        "blackshark-v3-pro".into()
    }

    fn icon_name(&self) -> String {
        "audio-headset".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![]
    }

    fn title(&self) -> String {
        "BlackShark V3 Pro".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let s = &self.headset;
        let description = if s.owner.is_none() {
            "Daemon unavailable".into()
        } else if !s.connected {
            "Headset disconnected".into()
        } else {
            let charging = if s.charging { " (charging)" } else { "" };
            format!(
                "{}%{} — Sidetone {}",
                s.battery_percentage, charging, s.sidetone
            )
        };
        ksni::ToolTip {
            icon_name: String::new(),
            icon_pixmap: vec![],
            title: "BlackShark V3 Pro".into(),
            description,
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = &self.headset;

        let battery_label = if s.owner.is_none() {
            "Daemon unavailable".into()
        } else if !s.connected {
            "Headset disconnected".into()
        } else {
            let charging = if s.charging { " (charging)" } else { "" };
            format!("Battery: {}%{}", s.battery_percentage, charging)
        };

        let mut items = vec![MenuItem::Standard(StandardItem {
            label: battery_label,
            enabled: false,
            ..Default::default()
        })];
        if let Some(error) = &self.error {
            items.push(MenuItem::Standard(StandardItem {
                label: error.clone(),
                enabled: false,
                ..Default::default()
            }));
        }
        items.push(MenuItem::Separator);

        if let Some(owner) = s.owner.as_ref().filter(|_| s.connected) {
            // Sidetone submenu
            let sidetone = s.sidetone;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!("Sidetone: {sidetone}"),
                submenu: (0u8..=15)
                    .map(|lvl| {
                        let label = if lvl == sidetone {
                            format!("• {lvl}")
                        } else {
                            format!("  {lvl}")
                        };
                        self.setting_item(label, owner, Setting::Sidetone(lvl))
                    })
                    .collect(),
                ..Default::default()
            }));

            // EQ preset submenu
            let eq = s.eq_preset;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "EQ: {}",
                    EQ_PRESET_NAMES
                        .get(eq as usize)
                        .copied()
                        .unwrap_or("Custom")
                ),
                submenu: EQ_PRESET_NAMES
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let i = i as u8;
                        let label = if i == eq {
                            format!("• {name}")
                        } else {
                            format!("  {name}")
                        };
                        self.setting_item(label, owner, Setting::Eq(i))
                    })
                    .collect(),
                ..Default::default()
            }));

            // ANC submenu — toggle + level
            let anc = s.anc_enabled;
            let anc_lvl = s.anc_level.max(1);
            let mut anc_submenu: Vec<MenuItem<Self>> = vec![
                self.setting_item(
                    if anc {
                        "Enabled ✓".into()
                    } else {
                        "Disabled".into()
                    },
                    owner,
                    Setting::Anc {
                        enabled: !anc,
                        level: anc_lvl,
                    },
                ),
                MenuItem::Separator,
            ];
            for lvl in 1u8..=4 {
                let label = format!(
                    "{} Level {lvl}",
                    if lvl == anc_lvl && anc { "•" } else { " " }
                );
                anc_submenu.push(self.setting_item(
                    label,
                    owner,
                    Setting::Anc {
                        enabled: true,
                        level: lvl,
                    },
                ));
            }
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "ANC: {}",
                    if anc {
                        format!("On (level {anc_lvl})")
                    } else {
                        "Off".into()
                    }
                ),
                submenu: anc_submenu,
                ..Default::default()
            }));

            // Power savings submenu
            let ps = s.power_savings_minutes;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "Power savings: {}",
                    if ps == 0 {
                        "Off".into()
                    } else {
                        format!("{ps} min")
                    }
                ),
                submenu: [0u8, 15, 30, 45, 60]
                    .iter()
                    .map(|&m| {
                        let base = if m == 0 {
                            "Off".into()
                        } else {
                            format!("{m} min")
                        };
                        let label = if m == ps {
                            format!("• {base}")
                        } else {
                            format!("  {base}")
                        };
                        self.setting_item(label, owner, Setting::PowerSavings(m))
                    })
                    .collect(),
                ..Default::default()
            }));

            items.push(MenuItem::Separator);
        }

        let daemon_status = if s.owner.is_some() {
            "reachable"
        } else {
            "unavailable"
        };
        let mut service_menu = vec![
            MenuItem::Standard(StandardItem {
                label: format!("Installed service: {}", self.installed_service.label()),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
        ];
        for (label, verb) in [("Start", "start"), ("Stop", "stop"), ("Restart", "restart")] {
            service_menu.push(MenuItem::Standard(StandardItem {
                label: label.into(),
                enabled: self.installed_service.can_manage(),
                activate: Box::new(move |tray: &mut Self| {
                    if tray.installed_service.can_manage() {
                        let request = tray.begin_request();
                        let _ = tray.actions.send(Action::ManageService { verb, request });
                    }
                }),
                ..Default::default()
            }));
        }
        items.push(MenuItem::SubMenu(SubMenu {
            label: format!("Daemon: {daemon_status}"),
            submenu: service_menu,
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: format!("v{}", env!("CARGO_PKG_VERSION")),
            enabled: false,
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: "Quit".into(),
            activate: Box::new(|_| std::process::exit(0)),
            ..Default::default()
        }));

        items
    }
}

const SERVICE_UNIT: &str = "blacksharkd.service";

async fn installed_service_status() -> InstalledService {
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            SERVICE_UNIT,
        ])
        .output()
        .await;
    match output {
        Ok(output) => InstalledService::from_properties(&String::from_utf8_lossy(&output.stdout)),
        Err(_) => InstalledService::Unavailable,
    }
}

async fn manage_service(verb: &str) -> Result<()> {
    let output = Command::new("systemctl")
        .args(["--user", verb, SERVICE_UNIT])
        .output()
        .await?;
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        let message = errors.trim().lines().next().unwrap_or("systemctl failed");
        anyhow::bail!("{message}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let conn = Connection::session().await?;
    let mut observer = observe_headset(&conn).await?;
    let (actions, mut requests) = mpsc::unbounded_channel();
    let (generation_tx, mut generation_rx) = watch::channel(0);
    let handle = BlacksharkTray {
        headset: HeadsetState::default(),
        installed_service: installed_service_status().await,
        actions,
        owner_generation: 0,
        latest_request: 0,
        error: None,
    }
    .spawn()
    .await?;

    let headset_handle = handle.clone();
    tokio::spawn(async move {
        loop {
            let observation = observer.next().await;
            let finished = observation.is_none();
            let headset = match observation {
                Some(Ok(headset)) => headset,
                Some(Err(error)) => {
                    eprintln!("could not observe blacksharkd: {error}");
                    HeadsetState::default()
                }
                None => HeadsetState::default(),
            };
            let updated = headset_handle
                .update(|tray| {
                    if tray.update_headset(headset) {
                        generation_tx.send_replace(tray.owner_generation);
                    }
                })
                .await;
            if finished || updated.is_none() {
                break;
            }
        }
    });

    let service_handle = handle.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // The initial service state was loaded before registering the tray.
        interval.tick().await;
        loop {
            interval.tick().await;
            let state = installed_service_status().await;
            if service_handle
                .update(|tray| tray.installed_service = state)
                .await
                .is_none()
            {
                break;
            }
        }
    });

    // Serialize tray actions while owner and property updates keep arriving independently.
    while let Some(action) = requests.recv().await {
        match action {
            Action::Set {
                owner,
                generation,
                setting,
                request,
            } => {
                let can_apply = handle
                    .update(|tray| tray.headset.connected && tray.has_owner(&owner, generation))
                    .await;
                if can_apply != Some(true) {
                    continue;
                }
                // Release the action queue if the pinned owner goes away before replying.
                let result = tokio::select! {
                    biased;
                    _ = generation_rx.wait_for(|current| *current != generation) => continue,
                    result = async {
                        let proxy = headset_proxy_for_owner(&conn, &owner).await?;
                        setting.apply(&proxy).await
                    } => result,
                };
                let error = result
                    .err()
                    .map(|error| format!("Could not set {}: {error}", setting.name()));
                handle
                    .update(|tray| tray.finish_setting(&owner, generation, request, error))
                    .await;
            }
            Action::ManageService { verb, request } => {
                if handle
                    .update(|tray| tray.installed_service.can_manage())
                    .await
                    != Some(true)
                {
                    continue;
                }
                let error = manage_service(verb)
                    .await
                    .err()
                    .map(|error| format!("Could not {verb} installed service: {error}"));
                let state = installed_service_status().await;
                handle
                    .update(|tray| {
                        tray.installed_service = state;
                        if request == tray.latest_request {
                            tray.error = error;
                        }
                    })
                    .await;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_service_status_distinguishes_absent_inactive_and_unreachable() {
        assert_eq!(
            InstalledService::from_properties("LoadState=not-found\nActiveState=inactive\n"),
            InstalledService::NotInstalled
        );
        assert_eq!(
            InstalledService::from_properties("ActiveState=inactive\nLoadState=loaded\n"),
            InstalledService::Loaded("inactive".into())
        );
        assert!(
            !InstalledService::from_properties("LoadState=masked\nActiveState=inactive\n")
                .can_manage()
        );
        assert_eq!(
            InstalledService::from_properties(""),
            InstalledService::Unavailable
        );
    }

    #[test]
    fn only_a_current_owner_failure_can_replace_the_tray_message() {
        let (actions, mut pending) = mpsc::unbounded_channel();
        let owner = OwnedUniqueName::try_from(":1.10").unwrap();
        let mut tray = BlacksharkTray {
            headset: HeadsetState {
                owner: Some(owner.clone()),
                connected: true,
                sidetone: 3,
                ..Default::default()
            },
            installed_service: InstalledService::NotInstalled,
            actions,
            owner_generation: 0,
            latest_request: 0,
            error: None,
        };
        let MenuItem::Standard(item) = tray.setting_item("4".into(), &owner, Setting::Sidetone(4))
        else {
            unreachable!();
        };
        (item.activate)(&mut tray);
        let Action::Set {
            owner: destination,
            generation,
            setting: Setting::Sidetone(4),
            request,
        } = pending.try_recv().unwrap()
        else {
            panic!("the setting should target the owner used to render the menu");
        };
        assert_eq!(destination, owner);
        assert_eq!(tray.headset.sidetone, 3);

        let newer = tray.begin_request();
        tray.finish_setting(&owner, generation, request, Some("obsolete request".into()));
        assert!(tray.error.is_none());
        tray.finish_setting(
            &owner,
            generation,
            newer,
            Some("current request failed".into()),
        );
        assert_eq!(tray.error.as_deref(), Some("current request failed"));
        assert_eq!(tray.headset.sidetone, 3);

        tray.update_headset(HeadsetState::default());
        tray.update_headset(HeadsetState {
            owner: Some(owner.clone()),
            connected: true,
            ..Default::default()
        });
        tray.finish_setting(&owner, generation, newer, Some("obsolete owner".into()));
        assert!(tray.error.is_none());
        (item.activate)(&mut tray);
        assert!(pending.try_recv().is_err());
    }
}
