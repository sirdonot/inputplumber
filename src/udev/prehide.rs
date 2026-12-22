//! Locks the source devices of auto-managed configs the moment udev creates
//! their nodes.
//!
//! Hiding a device normally starts after InputPlumber has noticed it, matched
//! it to a config and written its hide rules. Until then the node is open to
//! everyone, so a program like Steam can grab it first. The rules written here
//! come from the loaded configs and are installed while InputPlumber runs, so
//! matching nodes are locked before anything else is told about them.
//! InputPlumber runs as root and can still open them.

use std::{collections::BTreeSet, error::Error, fs};

use crate::config::{CompositeDeviceConfig, Evdev, Hidraw, Udev};

use super::{find_executable, reload_rules, RULES_PREFIX};

const RULE_PRIORITY: &str = "96";
const LOCK_LABEL: &str = "inputplumber_prehide_lock";
const END_LABEL: &str = "inputplumber_prehide_end";

fn rule_path() -> String {
    format!("{RULES_PREFIX}/{RULE_PRIORITY}-inputplumber-prehide.rules")
}

/// Conditions for one source device
struct Conditions {
    parts: Vec<String>,
    /// Rules without a vendor are skipped. They would be too broad.
    has_vendor: bool,
}

/// Converts a glob from a config into udev's pattern syntax. Returns None when
/// the glob uses something udev can't express.
fn to_udev_glob(glob: &str) -> Option<String> {
    if glob.is_empty() || glob.contains(|c| matches!(c, '"' | '\\' | '|' | '\n')) {
        return None;
    }
    let Some(open) = glob.find('{') else {
        return Some(glob.to_string());
    };
    let close = open + glob[open..].find('}')?;
    let prefix = &glob[..open];
    let options = &glob[open + 1..close];
    let suffix = &glob[close + 1..];
    if options.contains('{') || suffix.contains(|c| matches!(c, '{' | '}')) {
        return None;
    }
    let alternatives: Vec<String> = options
        .split(',')
        .map(|option| format!("{prefix}{option}{suffix}"))
        .collect();
    Some(alternatives.join("|"))
}

/// Builds a `KEY=="value"` condition. Without a value, any non-empty value matches.
fn condition(key: &str, value: Option<&str>) -> Option<String> {
    match value {
        Some(value) => Some(format!(r#"{key}=="{}""#, to_udev_glob(value)?)),
        None => Some(format!(r#"{key}=="?*""#)),
    }
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
}

fn evdev_conditions(evdev: &Evdev) -> Option<Conditions> {
    let mut parts = vec![r#"SUBSYSTEM=="input""#.to_string()];
    let mut has_vendor = false;
    if let Some(name) = evdev.name.as_deref() {
        parts.push(condition("ATTRS{name}", Some(name))?);
    }
    if let Some(phys) = evdev.phys_path.as_deref() {
        parts.push(condition("ATTRS{phys}", Some(phys))?);
    }
    if let Some(vendor) = evdev.vendor_id.as_deref() {
        parts.push(condition("ATTRS{id/vendor}", Some(vendor))?);
        has_vendor = true;
    }
    if let Some(product) = evdev.product_id.as_deref() {
        parts.push(condition("ATTRS{id/product}", Some(product))?);
    }
    Some(Conditions { parts, has_vendor })
}

fn hidraw_conditions(hidraw: &Hidraw) -> Option<Conditions> {
    // The name of a HID device is `bus:vendor:product.number`
    let vendor = hidraw.vendor_id?;
    let hid_id = match hidraw.product_id {
        Some(product) => format!("*:{vendor:04X}:{product:04X}.*"),
        None => format!("*:{vendor:04X}:*"),
    };
    let mut parts = vec![
        r#"SUBSYSTEM=="hidraw""#.to_string(),
        format!(r#"KERNELS=="{hid_id}""#),
    ];
    if let Some(interface) = hidraw.interface_num.filter(|n| *n >= 0) {
        parts.push(format!(r#"ATTRS{{bInterfaceNumber}}=="{interface:02x}""#));
    }
    if let Some(name) = hidraw.name.as_deref() {
        parts.push(condition("ENV{HID_NAME}", Some(name))?);
    }
    Some(Conditions {
        parts,
        has_vendor: true,
    })
}

fn udev_conditions(udev: &Udev) -> Option<Conditions> {
    // Rules can't express these
    if udev.dev_node.is_some()
        || udev.dev_path.is_some()
        || udev.sys_path.is_some()
        || udev.vendor_id.is_some()
        || udev.product_id.is_some()
        || udev.interface_number.is_some()
    {
        return None;
    }
    let subsystem = udev.subsystem.as_deref()?;
    if !matches!(subsystem, "input" | "hidraw") {
        return None;
    }

    let mut parts = vec![format!(r#"SUBSYSTEM=="{subsystem}""#)];
    let mut has_vendor = false;
    for attribute in udev.attributes.iter().flatten() {
        if !is_valid_name(&attribute.name) {
            return None;
        }
        let key = format!("ATTRS{{{}}}", attribute.name);
        parts.push(condition(&key, attribute.value.as_deref())?);
        if matches!(attribute.name.as_str(), "id/vendor" | "idVendor" | "modalias") {
            has_vendor = true;
        }
    }
    for property in udev.properties.iter().flatten() {
        if !is_valid_name(&property.name) {
            return None;
        }
        let key = format!("ENV{{{}}}", property.name);
        parts.push(condition(&key, property.value.as_deref())?);
    }
    if let Some(driver) = udev.driver.as_deref() {
        parts.push(condition("DRIVERS", Some(driver))?);
    }
    Some(Conditions { parts, has_vendor })
}

/// Returns one udev rule per source device that can be locked early
fn lock_rules(configs: &[CompositeDeviceConfig]) -> BTreeSet<String> {
    let mut rules = BTreeSet::new();
    for config in configs {
        let auto_manage = config
            .options
            .as_ref()
            .and_then(|options| options.auto_manage)
            .unwrap_or(false);
        if !auto_manage {
            continue;
        }

        for source in &config.source_devices {
            if source.ignore.unwrap_or(false) || source.passthrough.unwrap_or(false) {
                continue;
            }
            let found = [
                source.evdev.as_ref().and_then(evdev_conditions),
                source.hidraw.as_ref().and_then(hidraw_conditions),
                source.udev.as_ref().and_then(udev_conditions),
            ];
            for conditions in found.into_iter().flatten() {
                if !conditions.has_vendor {
                    continue;
                }
                rules.insert(format!(
                    r#"{}, GOTO="{LOCK_LABEL}""#,
                    conditions.parts.join(", ")
                ));
            }
        }
    }
    rules
}

fn render(rules: &BTreeSet<String>, chmod: &str, setfacl: &str) -> String {
    let rules = rules.iter().cloned().collect::<Vec<String>>().join("\n");
    format!(
        r#"# Locks the source devices of auto-managed configs when they appear.
# Managed by InputPlumber, this file is removed when InputPlumber stops.
ACTION!="add|change", GOTO="{END_LABEL}"
SUBSYSTEM!="input|hidraw", GOTO="{END_LABEL}"
KERNEL!="event[0-9]*|js[0-9]*|hidraw[0-9]*", GOTO="{END_LABEL}"
# Never lock virtual devices, like the ones InputPlumber creates, except for
# bluetooth devices which bluez creates as virtual devices.
DEVPATH=="/devices/virtual/*", DEVPATH!="/devices/virtual/misc/uhid/0005:*", GOTO="{END_LABEL}"
{rules}
GOTO="{END_LABEL}"
LABEL="{LOCK_LABEL}"
MODE="0000", GROUP="root", TAG-="uaccess", RUN+="{chmod} 000 $devnode", RUN+="{setfacl} -b $devnode"
LABEL="{END_LABEL}"
"#
    )
}

/// Installs the rules for the given configs
pub async fn install(configs: &[CompositeDeviceConfig]) -> Result<(), Box<dyn Error>> {
    let rules = lock_rules(configs);
    if rules.is_empty() {
        remove();
        return Ok(());
    }

    let chmod = find_executable("chmod").ok_or("Unable to determine chmod command location")?;
    let setfacl =
        find_executable("setfacl").ok_or("Unable to determine setfacl command location")?;
    let content = render(
        &rules,
        &chmod.to_string_lossy(),
        &setfacl.to_string_lossy(),
    );

    fs::create_dir_all(RULES_PREFIX)?;
    fs::write(rule_path(), content)?;
    reload_rules().await?;
    log::info!("Installed early hide rules for {} source devices", rules.len());

    Ok(())
}

/// Removes the rules. Devices that are still locked get restored the next time
/// udev retriggers them.
pub fn remove() {
    let _ = fs::remove_file(rule_path());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(yaml: &str) -> CompositeDeviceConfig {
        CompositeDeviceConfig::from_yaml(yaml.to_string()).unwrap()
    }

    const DS4: &str = r#"
version: 1
kind: CompositeDevice
name: Test
matches: []
options:
  auto_manage: true
source_devices:
  - group: gamepad
    evdev:
      name: "*Wireless Controller"
      vendor_id: "054c"
      product_id: "{09cc,05c4}"
      handler: event*
  - group: gamepad
    hidraw:
      vendor_id: 0x054c
      product_id: 0x05c4
  - group: gamepad
    blocked: true
    udev:
      attributes:
        - name: modalias
          value: "hid:b*v0000054Cp0000{09CC,05C4}"
      subsystem: hidraw
"#;

    #[test]
    fn expands_braces_into_alternatives() {
        assert_eq!(to_udev_glob("{09cc,05c4}").as_deref(), Some("09cc|05c4"));
        assert_eq!(to_udev_glob("a{b,c}d").as_deref(), Some("abd|acd"));
        assert_eq!(to_udev_glob("event*").as_deref(), Some("event*"));
        assert_eq!(to_udev_glob("a{b{c,d},e}"), None);
        assert_eq!(to_udev_glob("a|b"), None);
        assert_eq!(to_udev_glob("a\"b"), None);
    }

    #[test]
    fn builds_a_rule_for_each_source_device() {
        let rules = lock_rules(&[config(DS4)]);
        assert_eq!(rules.len(), 3);
        let all = rules.iter().cloned().collect::<Vec<_>>().join("\n");
        assert!(all.contains(r#"ATTRS{id/vendor}=="054c""#));
        assert!(all.contains(r#"ATTRS{id/product}=="09cc|05c4""#));
        assert!(all.contains(r#"KERNELS=="*:054C:05C4.*""#));
        assert!(all.contains(r#"ATTRS{modalias}=="hid:b*v0000054Cp000009CC|hid:b*v0000054Cp000005C4""#));
    }

    #[test]
    fn skips_configs_that_are_not_auto_managed() {
        let yaml = DS4.replace("auto_manage: true", "auto_manage: false");
        assert!(lock_rules(&[config(&yaml)]).is_empty());
    }

    #[test]
    fn skips_devices_without_a_vendor() {
        let yaml = r#"
version: 1
kind: CompositeDevice
name: Test
matches: []
options:
  auto_manage: true
source_devices:
  - group: keyboard
    evdev:
      name: AT Translated Set 2 keyboard
      handler: event*
"#;
        assert!(lock_rules(&[config(yaml)]).is_empty());
    }

    #[test]
    fn rendered_rules_have_matching_labels() {
        let rules = lock_rules(&[config(DS4)]);
        let content = render(&rules, "/bin/chmod", "/bin/setfacl");
        assert!(content.contains(r#"LABEL="inputplumber_prehide_lock""#));
        assert!(content.contains(r#"LABEL="inputplumber_prehide_end""#));
        assert!(content.contains("/bin/setfacl -b $devnode"));
    }
}
