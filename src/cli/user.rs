//! Per-user settings. They are read from `~/.config/inputplumber/config.yaml`
//! and sent to the InputPlumber daemon over DBus, so a regular user can change
//! them without editing the system configuration.

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use clap::Subcommand;
use serde::Deserialize;
use zbus::{names::BusName, Connection, Proxy};

use crate::constants::BUS_NAME;
use crate::input::emulated::is_gamepad_target;

const MANAGER_PATH: &str = "/org/shadowblip/InputPlumber/Manager";
const MANAGER_INTERFACE: &str = "org.shadowblip.InputManager";
const WATCH_INTERVAL: Duration = Duration::from_secs(2);

const TEMPLATE: &str = r##"# InputPlumber user settings
#
# These are applied by `inputplumber user apply`, and automatically while
# `inputplumber user watch` is running. Anything you remove or comment out goes
# back to the value in the device configs after InputPlumber restarts.

# The controller that games see: dualsense or xbox360.
# Change it with `inputplumber user emulate`.
emulated_device: dualsense

# The lightbar of a DualShock 4
lightbar:
  # "#rrggbb" or [red, green, blue]
  color: "#ffffff"

# Flash the lightbar when the battery is low and the controller is unplugged
low_battery_alert:
  enabled: true
  # The battery is low below this percentage
  percent: 20
"##;

#[derive(Subcommand, Debug, Clone)]
pub enum UserCommand {
    /// Create the settings file if it does not exist
    Init,
    /// Apply the settings once
    Apply,
    /// Keep the settings applied, also after InputPlumber restarts or the file changes
    Watch,
    /// Choose the controller that games see: dualsense, xbox360 or toggle
    Emulate {
        /// dualsense, xbox360 or toggle
        device: String,
    },
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct UserConfig {
    emulated_device: Option<String>,
    lightbar: Lightbar,
    low_battery_alert: LowBatteryAlert,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct Lightbar {
    color: Option<Color>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(untagged)]
enum Color {
    Hex(String),
    Rgb([u8; 3]),
}

impl Color {
    fn rgb(&self) -> Result<[u8; 3], String> {
        match self {
            Color::Rgb(rgb) => Ok(*rgb),
            Color::Hex(hex) => {
                let digits = hex.trim().trim_start_matches('#');
                if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("Invalid color '{hex}', use \"#rrggbb\""));
                }
                let value = u32::from_str_radix(digits, 16).map_err(|e| e.to_string())?;
                Ok([(value >> 16) as u8, (value >> 8) as u8, value as u8])
            }
        }
    }
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct LowBatteryAlert {
    enabled: Option<bool>,
    percent: Option<u8>,
}

/// Returns the id of the target device for a name like "xbox360"
fn target_id(name: &str) -> Result<String, String> {
    let name = name.trim().to_lowercase();
    let id = match name.as_str() {
        "dualsense" | "ds5" => "ds5",
        "dualsense-edge" | "ds5-edge" => "ds5-edge",
        "xbox360" | "xbox-360" | "x360" | "xb360" => "xb360",
        other if is_gamepad_target(other) => other,
        other => {
            return Err(format!(
                "Unknown controller '{other}'. Use dualsense, xbox360 or the id of a gamepad target device"
            ))
        }
    };
    Ok(id.to_string())
}

/// Returns the settings file content with the emulated device changed
fn with_emulated_device(content: &str, device: &str) -> String {
    let line = format!("emulated_device: {device}");
    let mut replaced = false;
    let mut lines: Vec<String> = Vec::new();
    for existing in content.lines() {
        if !replaced && existing.starts_with("emulated_device:") {
            lines.push(line.clone());
            replaced = true;
        } else {
            lines.push(existing.to_string());
        }
    }
    if !replaced {
        lines.insert(0, line);
    }
    lines.join("\n") + "\n"
}

fn config_path() -> Result<PathBuf, Box<dyn Error>> {
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir).join("inputplumber/config.yaml"));
    }
    let home = env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/inputplumber/config.yaml"))
}

fn load(path: &Path) -> Result<UserConfig, Box<dyn Error>> {
    if !path.exists() {
        return Ok(UserConfig::default());
    }
    let content = fs::read_to_string(path)?;
    Ok(serde_yaml::from_str(&content)?)
}

/// Creates the settings file from the template if it does not exist
fn ensure_file(path: &Path) -> Result<bool, Box<dyn Error>> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, TEMPLATE)?;
    Ok(true)
}

/// Returns the unique bus name that currently owns the InputPlumber name. It
/// changes when the daemon restarts.
async fn daemon_owner(conn: &Connection) -> Option<String> {
    let bus = BusName::from_static_str(BUS_NAME).ok()?;
    let dbus = zbus::fdo::DBusProxy::new(conn).await.ok()?;
    dbus.get_name_owner(bus)
        .await
        .ok()
        .map(|owner| owner.to_string())
}

/// Sends the settings to the daemon
async fn apply(conn: &Connection, config: &UserConfig) -> Result<(), Box<dyn Error>> {
    let proxy = Proxy::new(conn, BUS_NAME, MANAGER_PATH, MANAGER_INTERFACE).await?;

    // Check every setting before sending any, as a failed apply is retried
    let color = config.lightbar.color.as_ref().map(Color::rgb).transpose()?;
    let device = config.emulated_device.as_deref().map(target_id).transpose()?;

    if let Some([red, green, blue]) = color {
        proxy
            .call_method("SetLightbarColor", &(red, green, blue))
            .await?;
    }

    let alert = &config.low_battery_alert;
    if alert.enabled.is_some() || alert.percent.is_some() {
        let enabled = alert.enabled.unwrap_or(true);
        let percent = alert.percent.unwrap_or(20);
        proxy
            .call_method("SetLowBatteryAlert", &(enabled, percent))
            .await?;
    }

    if let Some(id) = device {
        proxy.call_method("SetEmulatedGamepad", &(id,)).await?;
    }

    Ok(())
}

async fn watch(conn: &Connection, path: &Path) -> Result<(), Box<dyn Error>> {
    // The daemon and file version the settings were last applied for
    let mut applied: Option<(String, Option<SystemTime>)> = None;
    loop {
        let owner = daemon_owner(conn).await;
        let modified = fs::metadata(path).and_then(|m| m.modified()).ok();
        match owner {
            None => applied = None,
            Some(owner) => {
                let current = Some((owner, modified));
                if applied != current {
                    match load(path) {
                        Ok(config) => match apply(conn, &config).await {
                            Ok(()) => {
                                log::info!("Applied the user settings from {}", path.display());
                                applied = current;
                            }
                            Err(e) => log::warn!("Failed to apply the user settings: {e}"),
                        },
                        Err(e) => {
                            log::warn!("Failed to read {}: {e}", path.display());
                            applied = current;
                        }
                    }
                }
            }
        }
        tokio::time::sleep(WATCH_INTERVAL).await;
    }
}

pub async fn handle_user(conn: Connection, cmd: UserCommand) -> Result<(), Box<dyn Error>> {
    let path = config_path()?;

    match cmd {
        UserCommand::Init => {
            if ensure_file(&path)? {
                println!("Created {}", path.display());
            } else {
                println!("{} already exists", path.display());
            }
        }
        UserCommand::Apply => {
            let config = load(&path)?;
            if daemon_owner(&conn).await.is_none() {
                return Err("InputPlumber daemon is not currently running".into());
            }
            apply(&conn, &config).await?;
            println!("Applied the settings from {}", path.display());
        }
        UserCommand::Watch => {
            log::info!("Watching {}", path.display());
            watch(&conn, &path).await?;
        }
        UserCommand::Emulate { device } => {
            ensure_file(&path)?;
            let config = load(&path)?;
            let device = match device.trim().to_lowercase().as_str() {
                "toggle" => {
                    let current = target_id(config.emulated_device.as_deref().unwrap_or("dualsense"))?;
                    if current == "xb360" {
                        "dualsense".to_string()
                    } else {
                        "xbox360".to_string()
                    }
                }
                other => {
                    target_id(other)?;
                    other.to_string()
                }
            };
            let content = fs::read_to_string(&path)?;
            fs::write(&path, with_emulated_device(&content, &device))?;
            println!("Emulated controller: {device}");

            // Apply it right away, without waiting for `inputplumber user watch`
            if daemon_owner(&conn).await.is_some() {
                apply(&conn, &load(&path)?).await?;
            } else {
                println!("InputPlumber is not running, it will be applied when it starts");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_is_valid() {
        let config: UserConfig = serde_yaml::from_str(TEMPLATE).unwrap();
        assert_eq!(config.emulated_device.as_deref(), Some("dualsense"));
        assert_eq!(config.lightbar.color.unwrap().rgb().unwrap(), [255, 255, 255]);
        assert_eq!(config.low_battery_alert.enabled, Some(true));
        assert_eq!(config.low_battery_alert.percent, Some(20));
    }

    #[test]
    fn missing_settings_stay_unset() {
        let config: UserConfig = serde_yaml::from_str("lightbar: {}").unwrap();
        assert_eq!(config, UserConfig::default());
    }

    #[test]
    fn reads_colors() {
        let config: UserConfig = serde_yaml::from_str("lightbar:\n  color: [1, 2, 3]").unwrap();
        assert_eq!(config.lightbar.color.unwrap().rgb().unwrap(), [1, 2, 3]);
        assert_eq!(Color::Hex("#ff8000".into()).rgb().unwrap(), [255, 128, 0]);
        assert!(Color::Hex("#ff80".into()).rgb().is_err());
        assert!(Color::Hex("#gg0000".into()).rgb().is_err());
    }

    #[test]
    fn names_the_controllers() {
        assert_eq!(target_id("dualsense").unwrap(), "ds5");
        assert_eq!(target_id("Xbox360").unwrap(), "xb360");
        assert_eq!(target_id("xbox-series").unwrap(), "xbox-series");
        assert!(target_id("default").is_err());
        assert!(target_id("mouse").is_err());
        assert!(target_id("nonsense").is_err());
    }

    #[test]
    fn changes_the_emulated_device_in_the_file() {
        let content = "# comment\nemulated_device: dualsense\nlightbar: {}\n";
        assert_eq!(
            with_emulated_device(content, "xbox360"),
            "# comment\nemulated_device: xbox360\nlightbar: {}\n"
        );
        assert_eq!(
            with_emulated_device("lightbar: {}\n", "xbox360"),
            "emulated_device: xbox360\nlightbar: {}\n"
        );
    }
}
