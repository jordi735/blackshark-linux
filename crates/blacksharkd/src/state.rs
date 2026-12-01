#[derive(Clone, Debug)]
pub struct SharedState {
    pub connected: bool,
    /// Keeps a reconnect observable if the watch receiver coalesces down and up.
    pub connection_generation: u64,
    pub battery_pct: u8,
    pub charging: bool,
    pub sidetone: u8,
    pub eq_preset: u8,
    pub anc_enabled: bool,
    pub anc_level: u8,
    pub power_savings_minutes: u8,
    /// Empty until the headset has been read.
    pub firmware_version: String,
}

impl SharedState {
    pub fn should_emit_battery_changed(&self, previous: &Self) -> bool {
        self.connected
            && (!previous.connected
                || self.connection_generation != previous.connection_generation
                || self.battery_pct != previous.battery_pct
                || self.charging != previous.charging)
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            connected: false,
            connection_generation: 0,
            battery_pct: 0,
            charging: false,
            sidetone: 0,
            eq_preset: 0,
            anc_enabled: false,
            anc_level: 1,
            power_savings_minutes: 0,
            firmware_version: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SharedState;

    #[test]
    fn battery_signal_tracks_charging_at_the_same_percentage() {
        let unplugged = SharedState {
            connected: true,
            battery_pct: 87,
            ..SharedState::default()
        };
        let charging = SharedState {
            charging: true,
            ..unplugged.clone()
        };

        assert!(charging.should_emit_battery_changed(&unplugged));
        assert!(unplugged.should_emit_battery_changed(&charging));
        assert!(!charging.should_emit_battery_changed(&charging));
    }

    #[test]
    fn battery_signal_reports_connection_and_percentage_changes() {
        let connected = SharedState {
            connected: true,
            battery_pct: 87,
            ..SharedState::default()
        };
        let disconnected = SharedState {
            connected: false,
            ..connected.clone()
        };
        let lower_battery = SharedState {
            battery_pct: 86,
            ..connected.clone()
        };

        assert!(connected.should_emit_battery_changed(&disconnected));
        assert!(connected.should_emit_battery_changed(&lower_battery));
        assert!(!disconnected.should_emit_battery_changed(&connected));
        let reconnected = SharedState {
            connection_generation: 1,
            ..connected.clone()
        };
        assert!(reconnected.should_emit_battery_changed(&connected));
    }
}
