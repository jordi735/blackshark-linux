use std::collections::HashMap;
use std::time::Duration;

use ordered_stream::{join, Join, OrderedStreamExt};
use tokio::time::timeout;
use zbus::message::{Sequence, Type};
use zbus::names::OwnedUniqueName;
use zbus::proxy::CacheProperties;
use zbus::{fdo, Connection, Error, MatchRule, Message, MessageStream, OwnedVariant, Result};

use crate::HeadsetProxy;

const HEADSET_SERVICE: &str = "net.blackshark1";
const HEADSET_PATH: &str = "/net/blackshark1/Headset";
const HEADSET_INTERFACE: &str = "net.blackshark1.Headset";
const BUS_INTERFACE: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(1);

type Properties = HashMap<String, OwnedVariant>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadsetState {
    /// The daemon's unique bus name. A missing owner means the daemon is unavailable.
    pub owner: Option<OwnedUniqueName>,
    pub connected: bool,
    pub battery_percentage: u8,
    pub charging: bool,
    pub eq_preset: u8,
    pub sidetone: u8,
    pub anc_enabled: bool,
    pub anc_level: u8,
    pub power_savings_minutes: u8,
    pub firmware_version: String,
}

impl HeadsetState {
    fn apply_properties(&mut self, properties: Properties) -> Result<()> {
        for (name, value) in properties {
            match name.as_str() {
                "Connected" => self.connected = value.try_into()?,
                "BatteryPercentage" => self.battery_percentage = value.try_into()?,
                "Charging" => self.charging = value.try_into()?,
                "EqPreset" => self.eq_preset = value.try_into()?,
                "Sidetone" => self.sidetone = value.try_into()?,
                "AncEnabled" => self.anc_enabled = value.try_into()?,
                "AncLevel" => self.anc_level = value.try_into()?,
                "PowerSavingsMinutes" => self.power_savings_minutes = value.try_into()?,
                "FirmwareVersion" => self.firmware_version = value.try_into()?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// Subscribe to ownership and state changes without sending hardware requests.
pub async fn observe_headset(connection: &Connection) -> Result<HeadsetObserver> {
    let owner_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BUS_INTERFACE)
        .path(BUS_PATH)
        .interface(BUS_INTERFACE)
        .member("NameOwnerChanged")
        .add_arg(HEADSET_SERVICE)
        .build()?;
    let headset_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path(HEADSET_PATH)
        .build()?;
    let owner_events = MessageStream::for_match_rule(owner_rule, connection, None).await?;
    let headset_events = MessageStream::for_match_rule(headset_rule, connection, None).await?;
    Ok(HeadsetObserver {
        connection: connection.clone(),
        events: join(owner_events, headset_events),
        state: HeadsetState::default(),
        snapshot_at: None,
        ownership_checked_at: None,
        has_charging_property: false,
        emit_initial: true,
        refresh_pending: Some(false),
    })
}

/// A proxy pinned to one daemon process. A replacement daemon never receives these calls.
pub async fn headset_proxy_for_owner<'a>(
    connection: &Connection,
    owner: &'a OwnedUniqueName,
) -> Result<HeadsetProxy<'a>> {
    HeadsetProxy::builder(connection)
        .destination(owner.as_str())
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

pub struct HeadsetObserver {
    connection: Connection,
    events: Join<MessageStream, MessageStream>,
    state: HeadsetState,
    snapshot_at: Option<Sequence>,
    ownership_checked_at: Option<Sequence>,
    has_charging_property: bool,
    emit_initial: bool,
    // Some(true) also refreshes unchanged owners after property invalidation.
    refresh_pending: Option<bool>,
}

impl HeadsetObserver {
    /// Read the initial snapshot and subsequent changes, including daemon restarts.
    pub async fn next(&mut self) -> Option<Result<HeadsetState>> {
        loop {
            let previous = self.state.clone();
            if let Some(force) = self.refresh_pending {
                // Keep the request pending while waiting on D-Bus. A select! caller may cancel.
                match self.refresh(force).await {
                    Ok(true) => self.refresh_pending = None,
                    Ok(false) => {}
                    Err(error) => {
                        self.refresh_pending = None;
                        return Some(Err(error));
                    }
                }
            } else {
                let message = match self.events.next().await? {
                    Ok(message) => message,
                    Err(error) => return Some(Err(error)),
                };
                if message
                    .header()
                    .path()
                    .is_some_and(|path| path.as_str() == BUS_PATH)
                {
                    if let Err(error) = self.owner_changed(&message) {
                        return Some(Err(error));
                    }
                } else if let Err(error) = self.apply_signal(&message) {
                    return Some(Err(error));
                }
            }

            if self.emit_initial || self.state != previous {
                self.emit_initial = false;
                return Some(Ok(self.state.clone()));
            }
        }
    }

    fn clear(&mut self) {
        self.state = HeadsetState::default();
        self.snapshot_at = None;
        self.has_charging_property = false;
    }

    fn owner_changed(&mut self, message: &Message) -> Result<()> {
        if self
            .ownership_checked_at
            .is_some_and(|checked| message.recv_position() <= checked)
        {
            return Ok(());
        }
        let body = message.body();
        let (_, previous, current): (&str, &str, &str) = body.deserialize()?;
        self.refresh_pending = Some(false);
        if previous != current
            && self.state.owner.as_ref().map(|owner| owner.as_str()) == Some(previous)
        {
            // Return the lost owner immediately, even when the replacement stalls on GetAll.
            self.clear();
        }
        Ok(())
    }

    // False keeps hydration pending after clearing the old view or timing out.
    async fn refresh(&mut self, force: bool) -> Result<bool> {
        loop {
            let owner = current_owner(&self.connection).await?;
            let current = owner.as_ref().map(|(name, _)| name);
            if self.state.owner.is_some() && self.state.owner.as_ref() != current {
                self.clear();
                return Ok(current.is_none());
            }
            let Some((owner, checked)) = owner else {
                return Ok(true);
            };
            if !force && self.state.owner.as_ref() == Some(&owner) {
                self.ownership_checked_at = Some(checked);
                return Ok(true);
            }
            let snapshot = timeout(
                SNAPSHOT_TIMEOUT,
                self.connection.call_method(
                    Some(owner.as_str()),
                    HEADSET_PATH,
                    Some(PROPERTIES_INTERFACE),
                    "GetAll",
                    &HEADSET_INTERFACE,
                ),
            )
            .await;

            // A previous owner may still answer on its unique name after releasing the service.
            let Some((confirmed, checked)) = current_owner(&self.connection).await? else {
                continue;
            };
            if confirmed != owner {
                continue;
            }

            let Ok(snapshot) = snapshot else {
                return Ok(false);
            };
            let snapshot = snapshot?;
            let properties: Properties = snapshot.body().deserialize()?;
            let has_charging_property = properties.contains_key("Charging");
            let mut state = HeadsetState {
                charging: self.state.owner.as_ref() == Some(&owner) && self.state.charging,
                owner: Some(owner),
                ..HeadsetState::default()
            };
            state.apply_properties(properties)?;
            self.state = state;
            self.snapshot_at = Some(snapshot.recv_position());
            self.ownership_checked_at = Some(checked);
            self.has_charging_property = has_charging_property;
            return Ok(true);
        }
    }

    fn apply_signal(&mut self, message: &Message) -> Result<()> {
        let Some(owner) = &self.state.owner else {
            return Ok(());
        };
        let header = message.header();
        if header.sender().map(|name| name.as_str()) != Some(owner.as_str()) {
            return Ok(());
        }
        let newer = self
            .snapshot_at
            .is_none_or(|snapshot| message.recv_position() > snapshot);
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        match (interface, member) {
            (Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")) if newer => {
                let body = message.body();
                let (interface, properties, invalidated): (&str, Properties, Vec<&str>) =
                    body.deserialize()?;
                if interface == HEADSET_INTERFACE {
                    if invalidated.is_empty() {
                        let has_charging_property = properties.contains_key("Charging");
                        let mut state = self.state.clone();
                        state.apply_properties(properties)?;
                        self.state = state;
                        self.has_charging_property |= has_charging_property;
                    } else {
                        self.refresh_pending = Some(true);
                    }
                }
            }
            (Some(HEADSET_INTERFACE), Some("BatteryChanged")) => {
                let (percentage, charging): (u8, bool) = message.body().deserialize()?;
                if newer {
                    self.state.battery_percentage = percentage;
                }
                // Older versions supply charging only through this signal, even during GetAll.
                if newer || !self.has_charging_property {
                    self.state.charging = charging;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

async fn current_owner(connection: &Connection) -> Result<Option<(OwnedUniqueName, Sequence)>> {
    let message = connection
        .call_method(
            Some(BUS_INTERFACE),
            BUS_PATH,
            Some(BUS_INTERFACE),
            "GetNameOwner",
            &HEADSET_SERVICE,
        )
        .await;
    match message {
        Ok(message) => {
            let owner = message.body().deserialize()?;
            Ok(Some((owner, message.recv_position())))
        }
        Err(Error::FDO(error)) if matches!(*error, fdo::Error::NameHasNoOwner(_)) => Ok(None),
        Err(error) => Err(error),
    }
}
