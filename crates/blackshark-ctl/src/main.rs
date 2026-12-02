use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use zbus::Connection;

use blackshark_client::{observe_headset, HeadsetProxy, HeadsetState};

const DAEMON_UNREACHABLE: &str = "cannot reach blacksharkd on the session bus \
                                 (is it running? systemctl --user status blacksharkd)";

#[derive(Parser)]
#[command(
    name = "blackshark-ctl",
    version,
    about = "Control the Razer BlackShark V3 Pro headset"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set EQ preset (0=flat, 1-4 confirmed presets, 5-8 flat with index)
    Eq {
        #[arg(value_name = "PRESET", value_parser = clap::value_parser!(u8).range(0..=8))]
        preset: u8,
    },
    /// Set sidetone level (0–15)
    Sidetone {
        #[arg(value_name = "LEVEL", value_parser = clap::value_parser!(u8).range(0..=15))]
        level: u8,
    },
    /// Query battery level
    Battery,
    /// Set Active Noise Cancellation
    Anc {
        #[arg(value_name = "on|off", action = clap::ArgAction::Set, value_parser = parse_bool)]
        enabled: bool,
        /// ANC strength level (1–4)
        #[arg(value_name = "LEVEL", default_value = "4",
              value_parser = clap::value_parser!(u8).range(1..=4))]
        level: u8,
    },
    /// Set power savings timeout
    PowerSavings {
        /// Minutes before auto-shutoff (0=off, 15, 30, 45, 60)
        #[arg(value_name = "MINUTES", value_parser = clap::builder::PossibleValuesParser::new(["0","15","30","45","60"]))]
        minutes: String,
    },
    /// Print full device status as JSON (useful for waybar / scripts)
    Status {
        /// Explicitly request JSON, the default status format
        #[arg(long = "json")]
        _json: bool,
    },
    /// Subscribe to all device signals and print changes as they arrive
    Monitor,
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!("expected on/off, got '{s}'")),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let command = Cli::parse().command;
    let is_status = matches!(command, Command::Status { .. });
    let result = run(command).await;
    if is_status {
        result.context(DAEMON_UNREACHABLE)
    } else {
        result
    }
}

async fn run(command: Command) -> Result<()> {
    let conn = Connection::session().await?;
    if matches!(command, Command::Monitor) {
        return cmd_monitor(&conn).await;
    }
    let proxy = HeadsetProxy::new(&conn).await?;

    if !matches!(command, Command::Status { .. }) {
        let connected = proxy
            .connected()
            .await
            .map_err(|e| anyhow::anyhow!("{DAEMON_UNREACHABLE}: {e}"))?;
        if !connected {
            bail!(
                "blacksharkd is running but the headset is not responding \
                 (powered on and paired? see journalctl --user -u blacksharkd)"
            );
        }
    }

    match command {
        Command::Eq { preset } => {
            proxy.set_eq(preset).await?;
            println!("EQ preset set to {preset}");
        }
        Command::Sidetone { level } => {
            proxy.set_sidetone(level).await?;
            println!("sidetone set to {level}");
        }
        Command::Battery => {
            let (pct, charging) = proxy.get_battery().await?;
            let charging = if charging { " (charging)" } else { "" };
            println!("battery: {pct}%{charging}");
        }
        Command::Anc { enabled, level } => {
            proxy.set_anc(enabled, level).await?;
            println!(
                "ANC: {} (level {level})",
                if enabled { "on" } else { "off" }
            );
        }
        Command::PowerSavings { minutes } => {
            let m: u8 = minutes.parse().unwrap();
            proxy.set_power_savings(m).await?;
            println!(
                "power savings: {}",
                if m == 0 {
                    "off".to_string()
                } else {
                    format!("{m} min")
                }
            );
        }
        Command::Status { .. } => cmd_status(&proxy).await?,
        Command::Monitor => unreachable!("monitor does not use a command proxy"),
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Status {
    connected: bool,
    battery_percentage: u8,
    eq_preset: u8,
    sidetone: u8,
    anc_enabled: bool,
    anc_level: u8,
    power_savings_minutes: u8,
    firmware_version: String,
}

async fn cmd_status(proxy: &HeadsetProxy<'_>) -> Result<()> {
    let status = Status {
        connected: proxy.connected().await?,
        battery_percentage: proxy.battery_percentage().await?,
        eq_preset: proxy.eq_preset().await?,
        sidetone: proxy.sidetone().await?,
        anc_enabled: proxy.anc_enabled().await?,
        anc_level: proxy.anc_level().await?,
        power_savings_minutes: proxy.power_savings_minutes().await?,
        firmware_version: match proxy.firmware_version().await {
            // The v0.1.7 release predates the FirmwareVersion property.
            Err(zbus::Error::FDO(error))
                if matches!(*error, zbus::fdo::Error::UnknownProperty(_)) =>
            {
                String::new()
            }
            result => result?,
        },
    };
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// monitor
// ---------------------------------------------------------------------------

async fn cmd_monitor(connection: &Connection) -> Result<()> {
    let mut observer = observe_headset(connection).await?;
    eprintln!("monitoring — press Ctrl+C to stop");

    let mut previous: Option<HeadsetState> = None;
    while let Some(update) = observer.next().await {
        let current = update?;
        if let Some(old) = previous.as_ref().filter(|old| old.owner == current.owner) {
            if old.connected != current.connected {
                println!("connected_changed  connected={}", current.connected);
            }
            if current.connected
                && (!old.connected
                    || old.battery_percentage != current.battery_percentage
                    || old.charging != current.charging)
            {
                println!(
                    "battery_changed  percentage={}  charging={}",
                    current.battery_percentage, current.charging
                );
            }
            if old.sidetone != current.sidetone {
                println!("sidetone_changed  sidetone={}", current.sidetone);
            }
        } else if current.connected {
            println!(
                "connected  battery={}% charging={} sidetone={}",
                current.battery_percentage, current.charging, current.sidetone
            );
        } else {
            println!("disconnected");
        }
        previous = Some(current);
    }
    bail!("monitor lost its session bus connection")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn anc_requires_a_positional_value_and_defaults_to_level_four() {
        let parsed = Cli::try_parse_from(["blackshark-ctl", "anc", "on"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Anc {
                enabled: true,
                level: 4
            }
        ));

        let Err(missing) = Cli::try_parse_from(["blackshark-ctl", "anc"]) else {
            panic!("an ANC value is required");
        };
        assert_eq!(missing.kind(), ErrorKind::MissingRequiredArgument);

        let Err(help) = Cli::try_parse_from(["blackshark-ctl", "anc", "--help"]) else {
            panic!("ANC help should be displayed");
        };
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        assert!(help.to_string().contains("anc <on|off> [LEVEL]"));
    }

    #[test]
    fn anc_accepts_boolean_aliases_and_valid_levels() {
        for (value, expected, level) in [
            ("off", false, 1),
            ("true", true, 2),
            ("false", false, 2),
            ("1", true, 3),
            ("0", false, 4),
        ] {
            let level_arg = level.to_string();
            let parsed = Cli::try_parse_from(["blackshark-ctl", "anc", value, &level_arg]).unwrap();
            let Command::Anc {
                enabled,
                level: parsed_level,
            } = parsed.command
            else {
                panic!("expected the ANC subcommand");
            };
            assert_eq!(enabled, expected);
            assert_eq!(parsed_level, level);
        }
    }

    #[test]
    fn anc_rejects_an_invalid_value_or_level() {
        for (value, level) in [("maybe", "1"), ("on", "0"), ("off", "5")] {
            let Err(error) = Cli::try_parse_from(["blackshark-ctl", "anc", value, level]) else {
                panic!("invalid ANC arguments should fail");
            };
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }
    }

    #[test]
    fn status_accepts_the_explicit_json_flag() {
        let default = Cli::try_parse_from(["blackshark-ctl", "status"]).unwrap();
        let explicit = Cli::try_parse_from(["blackshark-ctl", "status", "--json"]).unwrap();

        assert!(matches!(default.command, Command::Status { _json: false }));
        assert!(matches!(explicit.command, Command::Status { _json: true }));
    }

    #[test]
    fn disconnected_status_keeps_the_json_schema() {
        let status = Status {
            connected: false,
            battery_percentage: 0,
            eq_preset: 0,
            sidetone: 0,
            anc_enabled: false,
            anc_level: 1,
            power_savings_minutes: 0,
            firmware_version: String::new(),
        };

        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({
                "connected": false,
                "battery_percentage": 0,
                "eq_preset": 0,
                "sidetone": 0,
                "anc_enabled": false,
                "anc_level": 1,
                "power_savings_minutes": 0,
                "firmware_version": "",
            })
        );
    }
}
