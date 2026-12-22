//! DualShock 4 lightbar color and low battery reminder, controlled through the
//! sysfs files of the kernel driver. The behavior of the reminder follows
//! ds4drv (https://github.com/chrippa/ds4drv).

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use crate::config::{FixedRgbColor, LedConfig};

/// Time to wait after connecting before touching the lightbar, as the kernel
/// driver creates the LEDs and sets its own color after the input device.
const SETUP_DELAY: Duration = Duration::from_secs(1);
/// Time between connecting and the first battery check
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(5);
/// How long the fade from the current color to the configured one takes
const FADE_DURATION: Duration = Duration::from_millis(1500);
/// Time between two color updates during a fade
const FADE_STEP: Duration = Duration::from_millis(20);
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const FLASH_DURATION: Duration = Duration::from_secs(5);
/// Time the lightbar stays on, and then off, while flashing
const FLASH_STEP: Duration = Duration::from_millis(300);
/// The battery is low below this percentage
const LOW_BATTERY_PERCENT: u8 = 20;

/// Color requested at runtime: a request number followed by 8 bits each of
/// red, green and blue. 0 means that no color was requested.
static REQUESTED_COLOR: AtomicU64 = AtomicU64::new(0);

/// Change the color of every managed lightbar, including ones connected later
pub fn set_color(red: u8, green: u8, blue: u8) {
    store_color(&REQUESTED_COLOR, [red, green, blue]);
}

/// Low battery reminder requested at runtime: a request number, then whether
/// it is enabled (8 bits), then the battery percentage (8 bits). 0 means that
/// nothing was requested.
static REQUESTED_ALERT: AtomicU64 = AtomicU64::new(0);

/// Change the low battery reminder of every managed lightbar, including ones
/// connected later
pub fn set_low_battery_alert(enabled: bool, percent: u8) {
    store_alert(&REQUESTED_ALERT, enabled, percent);
}

fn store_alert(target: &AtomicU64, enabled: bool, percent: u8) {
    let settings = (u64::from(enabled) << 8) | u64::from(percent);
    let number = (target.load(Ordering::Relaxed) >> 16) + 1;
    target.store((number << 16) | settings, Ordering::Relaxed);
}

fn store_color(target: &AtomicU64, color: [u8; 3]) {
    target.store(color_request(color), Ordering::Relaxed);
}

/// Numbers all color requests, so that the newest one can be told apart
static REQUEST_NUMBER: AtomicU64 = AtomicU64::new(0);

/// Colors requested for single lightbars, keyed by the name of the gamepad
/// event device, such as "event5"
static DEVICE_COLORS: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Returns a new request for a color. A newer request is always larger.
pub fn color_request([red, green, blue]: [u8; 3]) -> u64 {
    let rgb = u64::from(u32::from_be_bytes([0, red, green, blue]));
    let number = REQUEST_NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
    (number << 24) | rgb
}

/// Set or forget the color request of the lightbar belonging to one event device
pub fn set_device_request(event: &str, request: Option<u64>) {
    let Ok(mut colors) = DEVICE_COLORS.lock() else {
        return;
    };
    match request {
        Some(request) => colors.insert(event.to_string(), request),
        None => colors.remove(event),
    };
}

fn device_request(syspath: &Path) -> Option<u64> {
    let event = syspath.file_name()?.to_str()?;
    DEVICE_COLORS.lock().ok()?.get(event).copied()
}

#[derive(Debug)]
struct Flash {
    end: Instant,
    next_toggle: Instant,
    lit: bool,
}

#[derive(Debug)]
struct Fade {
    /// Red, green and blue values the fade started from
    from: [u8; 3],
    start: Instant,
}

#[derive(Debug)]
pub struct Ds4Lightbar {
    /// Sysfs path of the gamepad event device
    syspath: PathBuf,
    config: LedConfig,
    color_pending: bool,
    next_color: Instant,
    fade: Option<Fade>,
    next_check: Instant,
    flash: Option<Flash>,
    requests: &'static AtomicU64,
    last_request: u64,
    alert_requests: &'static AtomicU64,
    last_alert_request: u64,
    low_battery_percent: u8,
}

impl Ds4Lightbar {
    pub fn new(syspath: impl Into<PathBuf>, config: LedConfig, now: Instant) -> Self {
        Self {
            syspath: syspath.into(),
            color_pending: config.fixed_color.is_some(),
            config,
            next_color: now + SETUP_DELAY,
            fade: None,
            next_check: now + FIRST_CHECK_DELAY,
            flash: None,
            requests: &REQUESTED_COLOR,
            last_request: 0,
            alert_requests: &REQUESTED_ALERT,
            last_alert_request: 0,
            low_battery_percent: LOW_BATTERY_PERCENT,
        }
    }

    /// Update the lightbar. This is cheap to call on every poll, as files are
    /// only accessed when something is due.
    pub fn tick(&mut self, now: Instant) {
        if let Err(e) = self.update(now) {
            log::warn!("Failed to update DualShock 4 lightbar: {e}");
        }
    }

    fn update(&mut self, now: Instant) -> io::Result<()> {
        // The newest of the request for all lightbars and the one for this one
        let request = self
            .requests
            .load(Ordering::Relaxed)
            .max(device_request(&self.syspath).unwrap_or(0));
        if request != self.last_request {
            self.last_request = request;
            let [.., r, g, b] = request.to_be_bytes();
            self.config.fixed_color = Some(FixedRgbColor { r, g, b });
            self.color_pending = true;
            self.fade = None;
        }

        let alert_request = self.alert_requests.load(Ordering::Relaxed);
        if alert_request != self.last_alert_request {
            self.last_alert_request = alert_request;
            self.config.low_battery_flash = Some(alert_request & 0x100 != 0);
            self.low_battery_percent = (alert_request & 0xff) as u8;
            self.next_check = now;
        }

        if self.color_pending && now >= self.next_color {
            self.next_color = now + SETUP_DELAY;
            self.apply_color(now)?;
        }

        if self.config.low_battery_flash == Some(true) && now >= self.next_check {
            self.next_check = now + CHECK_INTERVAL;
            if self.is_battery_low() {
                self.flash = Some(Flash {
                    end: now + FLASH_DURATION,
                    next_toggle: now,
                    lit: true,
                });
            }
        }

        let Some(flash) = self.flash.as_mut() else {
            return Ok(());
        };
        let finished = now >= flash.end;
        if !finished && now < flash.next_toggle {
            return Ok(());
        }

        // Always leave the light on when the flashing is over
        flash.lit = finished || !flash.lit;
        flash.next_toggle = now + FLASH_STEP;
        let value = u8::from(flash.lit);
        if finished {
            self.flash = None;
        }
        match self.find_led("global") {
            Some(led) => fs::write(led, value.to_string()),
            None => Ok(()),
        }
    }

    /// Move the lightbar one step closer to the configured color
    fn apply_color(&mut self, now: Instant) -> io::Result<()> {
        let Some(color) = self.config.fixed_color.as_ref() else {
            return Ok(());
        };
        let target = [color.r, color.g, color.b];
        // Try again later if the LEDs do not exist yet
        let (Some(red), Some(green), Some(blue)) = (
            self.find_led("red"),
            self.find_led("green"),
            self.find_led("blue"),
        ) else {
            return Ok(());
        };
        let leds = [red, green, blue];

        let fade = self.fade.get_or_insert_with(|| Fade {
            from: leds.each_ref().map(|led| {
                fs::read_to_string(led)
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0)
            }),
            start: now,
        });
        let elapsed = now.duration_since(fade.start).as_secs_f32();
        let progress = (elapsed / FADE_DURATION.as_secs_f32()).min(1.0);
        for ((led, from), to) in leds.iter().zip(fade.from).zip(target) {
            let value = f32::from(from) + (f32::from(to) - f32::from(from)) * progress;
            fs::write(led, (value.round() as u8).to_string())?;
        }

        self.next_color = now + FADE_STEP;
        self.color_pending = progress < 1.0;
        Ok(())
    }

    /// The directory of the HID device which owns both the LEDs and the battery
    fn hid_path(&self) -> Option<&Path> {
        self.syspath
            .ancestors()
            .find(|path| path.join("leds").is_dir())
    }

    /// Returns the brightness file of the LED with the given color name
    fn find_led(&self, name: &str) -> Option<PathBuf> {
        let suffix = format!(":{name}");
        fs::read_dir(self.hid_path()?.join("leds"))
            .ok()?
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))
            .map(|entry| entry.path().join("brightness"))
    }

    fn is_battery_low(&self) -> bool {
        let Some(hid_path) = self.hid_path() else {
            return false;
        };
        let Ok(supplies) = fs::read_dir(hid_path.join("power_supply")) else {
            return false;
        };
        supplies.flatten().any(|supply| {
            let read = |file| fs::read_to_string(supply.path().join(file)).unwrap_or_default();
            let capacity = read("capacity").trim().parse::<u8>();
            read("status").trim() == "Discharging"
                && capacity.is_ok_and(|percent| percent < self.low_battery_percent)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates a fake sysfs tree and returns its root and event device path
    fn fake_sysfs(name: &str, capacity: &str, status: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("ds4-{name}-{}", std::process::id()));
        for color in ["red", "green", "blue", "global"] {
            let led = root.join(format!("leds/input7:{color}"));
            fs::create_dir_all(&led).unwrap();
            fs::write(led.join("brightness"), "1").unwrap();
        }
        let battery = root.join("power_supply/ps-controller-battery-test");
        fs::create_dir_all(&battery).unwrap();
        fs::write(battery.join("capacity"), capacity).unwrap();
        fs::write(battery.join("status"), status).unwrap();
        let event = root.join("input/input7/event3");
        fs::create_dir_all(&event).unwrap();
        (root, event)
    }

    fn brightness(root: &Path, color: &str) -> String {
        fs::read_to_string(root.join(format!("leds/input7:{color}/brightness"))).unwrap()
    }

    fn config() -> LedConfig {
        LedConfig {
            fixed_color: Some(FixedRgbColor {
                r: 255,
                g: 128,
                b: 0,
            }),
            low_battery_flash: Some(true),
        }
    }

    #[test]
    fn fades_to_color_after_setup_delay() {
        let (root, event) = fake_sysfs("color", "95\n", "Discharging\n");
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event, config(), start);

        lightbar.tick(start);
        assert_eq!(brightness(&root, "red"), "1");
        lightbar.tick(start + SETUP_DELAY);
        assert_eq!(brightness(&root, "red"), "1");
        lightbar.tick(start + SETUP_DELAY + FADE_DURATION / 2);
        assert_eq!(brightness(&root, "red"), "128");
        assert_eq!(brightness(&root, "green"), "65");
        lightbar.tick(start + SETUP_DELAY + FADE_DURATION);
        assert_eq!(brightness(&root, "red"), "255");
        assert_eq!(brightness(&root, "green"), "128");
        assert_eq!(brightness(&root, "blue"), "0");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fades_to_a_color_requested_at_runtime() {
        static REQUESTS: AtomicU64 = AtomicU64::new(0);
        let (root, event) = fake_sysfs("runtime", "95\n", "Discharging\n");
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event, config(), start);
        lightbar.requests = &REQUESTS;
        lightbar.tick(start + SETUP_DELAY);
        lightbar.tick(start + SETUP_DELAY + FADE_DURATION);

        store_color(&REQUESTS, [10, 20, 30]);
        let changed = start + SETUP_DELAY + FADE_DURATION * 2;
        lightbar.tick(changed);
        lightbar.tick(changed + FADE_DURATION);
        assert_eq!(brightness(&root, "red"), "10");
        assert_eq!(brightness(&root, "green"), "20");
        assert_eq!(brightness(&root, "blue"), "30");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn follows_the_low_battery_alert_requested_at_runtime() {
        static ALERTS: AtomicU64 = AtomicU64::new(0);
        let (root, event) = fake_sysfs("alert", "50\n", "Discharging\n");
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event, config(), start);
        lightbar.alert_requests = &ALERTS;

        // 50% is not low until the limit is raised
        let first = start + FIRST_CHECK_DELAY;
        lightbar.tick(first);
        assert!(lightbar.flash.is_none());
        store_alert(&ALERTS, true, 60);
        lightbar.tick(first + FADE_STEP);
        assert!(lightbar.flash.is_some());
        assert_eq!(lightbar.low_battery_percent, 60);

        // Turning the reminder off stops new flashes
        lightbar.flash = None;
        store_alert(&ALERTS, false, 60);
        lightbar.tick(first + CHECK_INTERVAL * 2);
        assert!(lightbar.flash.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn follows_the_newest_of_its_own_and_the_shared_request() {
        static SHARED: AtomicU64 = AtomicU64::new(0);
        let (root, event) = fake_sysfs("own", "95\n", "Discharging\n");
        // A unique event name, as requests for single devices are shared
        let event = event.with_file_name("event-own-test");
        fs::create_dir_all(&event).unwrap();
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event.clone(), config(), start);
        lightbar.requests = &SHARED;

        store_color(&SHARED, [1, 1, 1]);
        set_device_request("event-own-test", Some(color_request([10, 20, 30])));
        lightbar.tick(start + SETUP_DELAY);
        assert_eq!(lightbar.config.fixed_color.as_ref().map(|c| c.b), Some(30));

        store_color(&SHARED, [2, 2, 2]);
        lightbar.tick(start + SETUP_DELAY * 2);
        assert_eq!(lightbar.config.fixed_color.as_ref().map(|c| c.b), Some(2));

        set_device_request("event-own-test", None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flashes_on_low_battery_and_stays_lit_afterwards() {
        let (root, event) = fake_sysfs("low", "15\n", "Discharging\n");
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event, config(), start);
        let flash_start = start + FIRST_CHECK_DELAY;

        lightbar.tick(flash_start);
        assert_eq!(brightness(&root, "global"), "0");
        lightbar.tick(flash_start + FLASH_STEP);
        assert_eq!(brightness(&root, "global"), "1");
        lightbar.tick(flash_start + FLASH_STEP * 2);
        assert_eq!(brightness(&root, "global"), "0");
        lightbar.tick(flash_start + FLASH_DURATION);
        assert_eq!(brightness(&root, "global"), "1");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn does_not_flash_while_charging() {
        let (root, event) = fake_sysfs("charging", "5\n", "Charging\n");
        let start = Instant::now();
        let mut lightbar = Ds4Lightbar::new(event, config(), start);

        lightbar.tick(start + FIRST_CHECK_DELAY);
        assert_eq!(brightness(&root, "global"), "1");
        fs::remove_dir_all(root).unwrap();
    }
}
